//! Business brief: once a day, the first time you're at the PC after 7 AM, the island walks
//! through the first news tab's three headlines (tabs and feeds: custom.json, see custom.rs).
//! Clicking one, or Win+Space → "Business news", opens the news card: your tabs,
//! three stories each in full (headline + summary); tap a story to
//! open the article; a click outside the card closes it. Feeds are fetched on a worker thread;
//! only the shown date is saved.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::HSTRING;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

use super::notify::{self, Icon};
use super::Plugin;
use crate::event::{self, Event};
use crate::island;
use crate::theme::{palette, settings};
use crate::win;

const STORIES: usize = 3;
/// While the card is up: poll for a click outside it.
const TIMER_OUTSIDE: usize = 0x8E86;
const FROM_HOUR: u16 = 7;
/// How often to look whether it's time for today's brief.
const TIMER_CHECK: usize = 0x8E80;
const CHECK_MS: u32 = 5 * 60_000;
/// Next headline.
const TIMER_NEXT: usize = 0x8E81;
/// Show the brief now (search command).
const TIMER_NOW: usize = 0x8E82;
/// Fresh headlines arrived from the worker.
const TIMER_READY: usize = 0x8E83;
const SHOW_MS: u32 = 8000;
/// Open the news card (island headline clicked).
const TIMER_CARD: usize = 0x8E84;
/// Hide the card after a while untouched.
const TIMER_CARD_HIDE: usize = 0x8E85;
const CARD_IDLE_MS: u32 = 120_000;
/// Headlines older than this are fetched again.
const STALE: Duration = Duration::from_secs(2 * 3600);

#[derive(Clone, Debug, PartialEq)]
struct Story {
    title: String,
    summary: String,
    link: String,
    source: String,
}

/// A news tab: its name (custom.json) and stories.
type Cat = (String, Vec<Story>);

/// Every tab, from the worker.
static READY: Mutex<Option<Vec<Cat>>> = Mutex::new(None);

// ───────────────────────────── parsing (pure) ─────────────────────────────

/// Decode the entities feeds use and drop CDATA wrappers, HTML tags and extra whitespace.
fn clean(s: &str) -> String {
    let s = s.replace("<![CDATA[", "").replace("]]>", "");
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let mut out = out.replace("&nbsp;", " ").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">");
    // Numeric entities (&#8217;), then &amp; last so "&amp;lt;" stays "&lt;".
    while let Some(i) = out.find("&#") {
        let Some(j) = out[i..].find(';').map(|j| i + j) else { break };
        let code = &out[i + 2..j];
        let ch = code.strip_prefix(['x', 'X']).map_or_else(|| code.parse().ok(), |h| u32::from_str_radix(h, 16).ok()).and_then(char::from_u32);
        match ch {
            Some(c) => out.replace_range(i..=j, &c.to_string()),
            None => break,
        }
    }
    out.replace("&amp;", "&").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tag<'a>(item: &'a str, name: &str) -> &'a str {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    item.find(&open).and_then(|i| item[i + open.len()..].find(&close).map(|j| &item[i + open.len()..i + open.len() + j])).unwrap_or("")
}

/// The stories of an RSS feed, in the feed's (editor-ranked) order.
fn parse_rss(xml: &str, source: &str) -> Vec<Story> {
    xml.split("<item")
        .skip(1)
        .filter_map(|item| {
            let title = clean(tag(item, "title"));
            let link = clean(tag(item, "link"));
            (!title.is_empty() && link.starts_with("http")).then(|| Story { title, summary: clean(tag(item, "description")), link, source: source.into() })
        })
        .collect()
}

/// Take turns between feeds (one from each, then the next…), skipping repeated headlines.
fn pick(feeds: Vec<Vec<Story>>, n: usize) -> Vec<Story> {
    let mut out: Vec<Story> = Vec::new();
    let longest = feeds.iter().map(Vec::len).max().unwrap_or(0);
    for i in 0..longest {
        for f in &feeds {
            if let Some(s) = f.get(i) {
                if out.len() < n && !out.iter().any(|o| o.title.eq_ignore_ascii_case(&s.title)) {
                    out.push(s.clone());
                }
            }
        }
    }
    out
}

/// At most `max` characters, cut at a word, with "…".
fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(a, _)| a).trim_end_matches([',', ';', ':', '-', ' ']);
    format!("{cut}\u{2026}")
}

/// The summary's first sentence (feeds often add a second, or a byline).
fn first_sentence(s: &str) -> String {
    let end = s.char_indices().find(|&(i, c)| matches!(c, '.' | '!' | '?') && s[i + 1..].starts_with(' ')).map_or(s.len(), |(i, _)| i + 1);
    s[..end].to_string()
}

/// The card's summary: up to two sentences, at most ~260 characters.
fn card_summary(s: &str) -> String {
    let one = first_sentence(s);
    let rest = s[one.len()..].trim_start();
    let two = if rest.is_empty() { one.clone() } else { format!("{one} {}", first_sentence(rest)) };
    short(if two.chars().count() <= 260 { &two } else { &one }, 260)
}

// ───────────────────────────── the news card ─────────────────────────────

use crate::event::{Btn, MouseEv, MouseKind};
use crate::gfx::*;
use crate::motion::Rect;
use crate::ui::{Button, Fill, Label, View};
use windows::UI::Composition::{ContainerVisual, Visual};

/// One tab's stories: their container and (row rect in view px, link).
struct Tab {
    group: ContainerVisual,
    rows: Vec<(Rect, String)>,
}

/// Every tab's stories in full; tap one to read it, a tab to switch.
struct NewsCard {
    root: ContainerVisual,
    hl: Fill,
    close: Button,
    tab_buttons: Vec<Button>,
    tabs: Vec<Tab>,
    sel: usize,
    labels: Vec<Label>,
    w: f32,
    h: f32,
    hover: Option<usize>,
}

impl NewsCard {
    fn new(cats: &[Cat], day: &str, sel: usize) -> NewsCard {
        let p = palette();
        let w = s(640.0);
        let root = container();
        let hl = Fill::new(p.inner_hover);
        hl.visual.opacity(0.0);
        add(&root, &hl.visual);
        let mut labels = Vec::new();
        let head = Label::new("News", Font::display(17.0, 600), p.text, w);
        let date = Label::new(day, Font::text(12.0), p.subtext, s(200.0));
        head.pos(0.0, 0.0);
        date.pos(head.w + s(10.0), (head.h - date.h) / 2.0 + s(1.0));
        add(&root, &head.visual);
        add(&root, &date.visual);
        let mut close = Button::glyph("\u{E711}", 12.0);
        let cb = s(28.0);
        close.set_rect(Rect::new((w - cb) as f64, ((head.h - cb) / 2.0) as f64, cb as f64, cb as f64), cb / 2.0);
        add(&root, &close.root);
        let ty = head.h + s(10.0);
        let th = s(30.0);
        let mut tab_buttons = Vec::new();
        let mut tx = 0.0f32;
        for (name, _) in cats {
            let mut b = Button::text(name, Font::semibold(12.5));
            let bw = match &b.content {
                crate::ui::Content::Text(l) | crate::ui::Content::Glyph(l) => l.w,
            } + s(26.0);
            b.solid = true;
            b.set_rect(Rect::new(tx as f64, ty as f64, bw as f64, th as f64), th / 2.0);
            add(&root, &b.root);
            tx += bw + s(6.0);
            tab_buttons.push(b);
        }
        // Each tab's rows, all laid out from the same top; only the selected tab shows.
        let top0 = ty + th + s(10.0);
        let pad = s(10.0);
        let inner = w - pad * 2.0;
        let mut tabs = Vec::new();
        let mut bottom = top0;
        for (_, stories) in cats {
            let group = container();
            let mut rows = Vec::new();
            let mut y = top0;
            if stories.is_empty() {
                let none = Label::new("Couldn't load these headlines right now.", Font::text(13.0), p.subtext, inner);
                none.pos(pad, y + pad);
                add(&group, &none.visual);
                y += none.h + pad * 2.0;
                labels.push(none);
            }
            for st in stories {
                let top = y;
                let src = Label::new(&st.source.to_uppercase(), Font::semibold(10.5), p.accent, inner);
                let title = Label::new(&st.title, Font::semibold(15.0).wrapped(), p.text, inner);
                let sum = card_summary(&st.summary);
                let body = (!sum.is_empty()).then(|| Label::new(&sum, Font::text(13.0).wrapped(), p.subtext, inner));
                let mut ly = y + pad;
                src.pos(pad, ly);
                ly += src.h + s(3.0);
                title.pos(pad, ly);
                ly += title.h;
                if let Some(b) = &body {
                    ly += s(3.0);
                    b.pos(pad, ly);
                    ly += b.h;
                }
                y = ly + pad;
                rows.push((Rect::new(0.0, top as f64, w as f64, (y - top) as f64), st.link.clone()));
                for l in [Some(src), Some(title), body].into_iter().flatten() {
                    add(&group, &l.visual);
                    labels.push(l);
                }
                y += s(4.0);
            }
            bottom = bottom.max(y);
            add(&root, &group);
            tabs.push(Tab { group, rows });
        }
        let hint = Label::new("Tap a story to read it \u{00B7} click outside to close", Font::text(11.5), p.subtext, w);
        hint.pos(0.0, bottom + s(4.0));
        add(&root, &hint.visual);
        let h = bottom + s(4.0) + hint.h;
        labels.extend([head, date, hint]);
        let mut c = NewsCard { root, hl, close, tab_buttons, tabs, sel: 0, labels, w, h, hover: None };
        c.select(sel.min(cats.len().saturating_sub(1)));
        c
    }

    fn select(&mut self, i: usize) {
        self.sel = i;
        for (k, t) in self.tabs.iter().enumerate() {
            t.group.visible(k == i);
        }
        for (k, b) in self.tab_buttons.iter_mut().enumerate() {
            b.active = k == i;
            b.theme_changed();
        }
        self.hover = None;
        self.hl.visual.opacity(0.0);
    }

    fn rows(&self) -> &[(Rect, String)] {
        self.tabs.get(self.sel).map(|t| t.rows.as_slice()).unwrap_or(&[])
    }
}

impl View for NewsCard {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        win::set_timer(TIMER_CARD_HIDE, CARD_IDLE_MS); // still being read
        if self.close.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
            event::post(Event::Timer(TIMER_CARD_HIDE));
            return true;
        }
        crate::motion::request_frame();
        let mut picked = None;
        for (k, b) in self.tab_buttons.iter_mut().enumerate() {
            if b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
                picked = Some(k);
            }
        }
        if let Some(k) = picked {
            self.select(k);
            return true;
        }
        let at = self.rows().iter().position(|(r, _)| r.contains(ev.x as f64, ev.y as f64));
        if at != self.hover {
            self.hover = at;
            match at {
                Some(i) => {
                    let r = self.rows()[i].0;
                    self.hl.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, s(12.0));
                    self.hl.visual.opacity(1.0);
                }
                None => self.hl.visual.opacity(0.0),
            }
            win::set_hand_cursor(at.is_some());
        }
        if let (MouseKind::Up(Btn::Left), Some(i)) = (ev.kind, at) {
            crate::apps::launch(&self.rows()[i].1.clone());
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut busy = self.close.tick(dt);
        for b in &mut self.tab_buttons {
            busy |= b.tick(dt);
        }
        busy
    }
    fn theme_changed(&mut self) {
        self.close.theme_changed();
        for b in &mut self.tab_buttons {
            b.theme_changed();
        }
        let _ = &self.labels;
    }
}

// ───────────────────────────── system ─────────────────────────────

fn fetch(url: &str) -> Option<String> {
    use windows::Foundation::Uri;
    use windows::Storage::Streams::DataReader;
    use windows::Web::Http::HttpClient;
    let client = HttpClient::new().ok()?;
    let resp = super::calendar::wait_p(&client.GetAsync(&Uri::CreateUri(&HSTRING::from(url)).ok()?).ok()?, 15_000)?;
    if !resp.IsSuccessStatusCode().unwrap_or(false) {
        return None;
    }
    let buf = super::calendar::wait_p(&resp.Content().ok()?.ReadAsBufferAsync().ok()?, 15_000)?;
    let mut bytes = vec![0u8; buf.Length().ok()? as usize];
    DataReader::FromBuffer(&buf).ok()?.ReadBytes(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Fetch every feed on a worker thread; the UI thread hears TIMER_READY.
fn fetch_all() {
    std::thread::spawn(|| {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let cats = crate::custom::get().news.iter().map(|t| (t.name.clone(), pick(t.feeds.iter().map(|f| fetch(&f.url).map(|x| parse_rss(&x, &f.name)).unwrap_or_default()).collect(), STORIES))).collect();
        *READY.lock().unwrap() = Some(cats);
        event::post(Event::Timer(TIMER_READY));
    });
}

/// (today "YYYY-MM-DD", hour).
fn today() -> (String, u16) {
    let t = unsafe { GetLocalTime() };
    (format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay), t.wHour)
}

/// Keyboard or mouse used in the last minute (you're at the PC, not just the PC is on).
fn active() -> bool {
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { GetLastInputInfo(&mut li).as_bool() && GetTickCount().wrapping_sub(li.dwTime) < 60_000 }
}

fn shown_file() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("news-shown")
}

pub fn show_now() {
    event::post(Event::Timer(TIMER_NOW));
}

// ───────────────────────────── plugin ─────────────────────────────

struct News {
    /// The first tab's stories (the morning brief walks these).
    stories: Vec<Story>,
    cats: Vec<Cat>,
    fetched: Option<Instant>,
    fetching: bool,
    /// Show as soon as the fetch lands (daily brief or "Business news").
    want: bool,
    /// Index of the next headline to show while the brief plays.
    next: usize,
    /// Open the card (not the island walk) when the stories arrive.
    want_card: bool,
    card: Option<crate::toast::Toast>,
}

impl News {
    fn show_card(&mut self) {
        win::kill_timer(TIMER_NEXT);
        island::hide("news");
        if self.card.is_none() {
            self.card = crate::toast::Toast::new().ok();
        }
        let t = unsafe { GetLocalTime() };
        const M: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let day = format!("{} {}", t.wDay, M[(t.wMonth.clamp(1, 12) - 1) as usize]);
        let cats = self.cats.clone();
        if let Some(c) = &mut self.card {
            c.show_with_radius(Box::new(NewsCard::new(&cats, &day, 0)), Some(s(22.0)));
            c.clicked_outside(); // prime: the click that opened it doesn't count
            win::set_timer(TIMER_CARD_HIDE, CARD_IDLE_MS);
            win::set_timer(TIMER_OUTSIDE, 120);
        }
    }

    fn hide_card(&mut self) {
        win::kill_timer(TIMER_CARD_HIDE);
        win::kill_timer(TIMER_OUTSIDE);
        if let Some(c) = &mut self.card {
            c.hide();
        }
    }
    fn check(&mut self) {
        let (day, hour) = today();
        if !settings().news_brief || hour < FROM_HOUR || std::fs::read_to_string(shown_file()).ok().as_deref() == Some(day.as_str()) {
            return;
        }
        // Not over a game / film / meeting, and only when you're actually here.
        if !active() || island::is_quiet() || crate::shell::foreground_fullscreen() {
            return;
        }
        self.start(false);
    }

    /// `card`: open the news card (search command) instead of walking the island.
    fn start(&mut self, card: bool) {
        self.want = true;
        self.want_card = card;
        if self.fetched.is_some_and(|t| t.elapsed() < STALE) && self.cats.iter().any(|c| !c.1.is_empty()) {
            self.play();
        } else if !self.fetching {
            self.fetching = true;
            fetch_all();
        }
    }

    fn ready(&mut self) {
        self.fetching = false;
        if let Some(c) = READY.lock().unwrap().take() {
            if c.iter().any(|v| !v.1.is_empty()) {
                self.stories = c.first().map(|t| t.1.clone()).unwrap_or_default();
                self.cats = c;
                self.fetched = Some(Instant::now());
            }
        }
        if self.want {
            // (The daily brief just tries again at the next check: offline is no news.)
            if !self.want_card && self.stories.is_empty() {
                self.want = false;
            } else if self.cats.iter().all(|c| c.1.is_empty()) {
                self.want = false;
                let v = notify::toast(Icon::Glyph("\u{E8A5}", palette().accent), "Business news", "Couldn't reach the news feeds");
                notify::transient("news", 50, 3.0, v, None);
            } else {
                self.play();
            }
        }
    }

    fn play(&mut self) {
        self.want = false;
        if std::mem::take(&mut self.want_card) {
            self.show_card();
            return;
        }
        let _ = std::fs::write(shown_file(), today().0);
        self.next = 0;
        self.show_next();
    }

    fn show_next(&mut self) {
        win::kill_timer(TIMER_NEXT);
        let Some(s) = self.stories.get(self.next).cloned() else { return };
        self.next += 1;
        let n = self.stories.len();
        let sub = match first_sentence(&s.summary) {
            x if x.is_empty() => format!("{} \u{00B7} {}/{n}", s.source, self.next),
            x => format!("{} \u{00B7} {}/{n} \u{00B7} {}", s.source, self.next, short(&x, 90)),
        };
        let v = notify::toast(Icon::Glyph("\u{E8A5}", palette().accent), &short(&s.title, 72), &sub);
        // Priority 45: above music, below calls and alerts; Quiet / fullscreen hold it back.
        // A click opens the card with every story in full (not straight to one link).
        notify::transient("news", 45, SHOW_MS as f64 / 1000.0 + 0.4, v, Some(Rc::new(|| {
            event::post(Event::Timer(TIMER_CARD));
        })));
        if self.next < n {
            win::set_timer(TIMER_NEXT, SHOW_MS);
        }
    }
}

impl Plugin for News {
    fn name(&self) -> &'static str {
        "news"
    }
    fn init(&mut self) {
        win::set_timer(TIMER_CHECK, CHECK_MS);
    }
    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_CHECK) => self.check(),
            Event::Timer(TIMER_NOW) => self.start(true),
            Event::Timer(TIMER_READY) => self.ready(),
            Event::Timer(TIMER_NEXT) => self.show_next(),
            Event::Timer(TIMER_CARD) => self.show_card(),
            Event::Timer(TIMER_CARD_HIDE) => self.hide_card(),
            Event::Timer(TIMER_OUTSIDE) => {
                if self.card.as_mut().is_some_and(|c| c.clicked_outside()) {
                    self.hide_card();
                }
            }
            Event::Mouse { win: id, ev } => {
                if let Some(c) = self.card.as_mut().filter(|c| c.id() == *id) {
                    c.mouse(*ev);
                }
            }
            _ => {}
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.card.as_mut().is_some_and(|c| c.tick(dt))
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(News { stories: Vec::new(), cats: Vec::new(), fetched: None, fetching: false, want: false, next: 0, want_card: false, card: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BL: &str = r#"<rss><channel><title>BL</title><item><title><![CDATA[Banks tighten AI controls]]></title><description><![CDATA[The move follows tests. Several banks set up teams.]]></description><link><![CDATA[https://bl.example/a]]></link></item><item><title>RBI holds rate &amp; signals cut</title><link>https://bl.example/b</link></item></channel></rss>"#;
    const MINT: &str = r#"<rss><channel><item> <title><![CDATA[Who is Baba Kalyani?]]></title> <link><![CDATA[https://mint.example/c]]></link> <description><![CDATA[<p>The legal battle pits Baba Kalyani against his family.</p>]]></description></item><item><title>rbi holds rate &amp; signals cut</title><link>https://mint.example/d</link></item></channel></rss>"#;

    #[test]
    fn parses_cdata_entities_and_html() {
        let s = parse_rss(BL, "BusinessLine");
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].title, "Banks tighten AI controls");
        assert_eq!(s[0].link, "https://bl.example/a");
        assert_eq!(s[1].title, "RBI holds rate & signals cut");
        assert_eq!(parse_rss(MINT, "Mint")[0].summary, "The legal battle pits Baba Kalyani against his family.");
        assert_eq!(clean("Tata&#8217;s &#x20B9;1 lakh &amp;lt;crore&amp;gt;"), "Tata\u{2019}s \u{20B9}1 lakh &lt;crore&gt;");
    }

    #[test]
    fn picks_in_turns_without_repeats() {
        let p = pick(vec![parse_rss(BL, "BusinessLine"), parse_rss(MINT, "Mint")], 3);
        let titles: Vec<&str> = p.iter().map(|s| s.title.as_str()).collect();
        // BL #1, Mint #1, BL #2 — Mint #2 is the same story as BL #2.
        assert_eq!(titles, ["Banks tighten AI controls", "Who is Baba Kalyani?", "RBI holds rate & signals cut"]);
    }

    #[test]
    fn card_summary_keeps_two_sentences() {
        assert_eq!(card_summary("The move follows tests. Several banks set up teams. Byline here."), "The move follows tests. Several banks set up teams.");
        assert_eq!(card_summary("Only one."), "Only one.");
        assert_eq!(card_summary(""), "");
        let long = format!("{}. Second.", "word ".repeat(80).trim_end());
        assert!(card_summary(&long).chars().count() <= 261);
    }

    #[test]
    fn shortens_at_words() {
        assert_eq!(first_sentence("The move follows tests. Several banks set up teams."), "The move follows tests.");
        assert_eq!(first_sentence("No full stop here"), "No full stop here");
        assert_eq!(short("Reliance Industries posts record quarterly profit", 30), "Reliance Industries posts\u{2026}");
        assert_eq!(short("Short", 30), "Short");
    }
}
