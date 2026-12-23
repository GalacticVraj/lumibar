//! Media — every SMTC source (Spotify desktop/web, Chrome, Edge, Firefox, any app that
//! publishes Windows media sessions) becomes a live island activity, and the island grows into
//! a full player sheet on click.
//!
//! All WinRT async work runs on a dedicated MTA worker; it sends plain data back through a
//! channel and nudges the UI thread. Equalizer bars are compositor keyframe animations, so a
//! playing song costs zero frames on our side.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows::core::{Interface, HSTRING};
use windows::Foundation::{EventRegistrationToken, IAsyncOperation, TimeSpan, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Graphics::Imaging::IWICBitmapSource;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::UI::Color;
use windows::UI::Composition::{AnimationIterationBehavior, ContainerVisual, Visual};

use super::notify::wait;
use super::Plugin;
use crate::event::{self, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::theme::palette;
use crate::ui::{Button, Content, Fill, Img, Label, Slider, View, ViewRc};
use crate::win;

const TIMER_PROGRESS: usize = 0x3ED1;
const TIMER_HIDE: usize = 0x3ED2;
const GLYPH_PREV: &str = "\u{E892}";
const GLYPH_PLAY: &str = "\u{E768}";
const GLYPH_PAUSE: &str = "\u{E769}";
const GLYPH_NEXT: &str = "\u{E893}";
const GLYPH_NOTE: &str = "\u{E8D6}";

// ───────────────────────────── worker ↔ UI messages ─────────────────────────────

enum Msg {
    Props { title: String, artist: String, app: String, art: Option<Vec<u8>> },
    Playback { playing: bool },
    /// Position/end in seconds, already extrapolated to "now".
    Timeline { pos: f64, end: f64 },
    NoSession,
}

enum Cmd {
    Toggle,
    Next,
    Prev,
    Seek(f64),
}

/// 100ns ticks since 1601 (WinRT DateTime) for "now".
fn now_ticks() -> i64 {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64 / 100).unwrap_or(0);
    unix + 11_644_473_600 * 10_000_000
}

fn send_props(s: &Session, tx: &Sender<Msg>) {
    let Some(p) = s.TryGetMediaPropertiesAsync().ok().and_then(|op| wait(&op, 3000)) else { return };
    let art = p.Thumbnail().ok().and_then(|t| {
        let stream = wait(&t.OpenReadAsync().ok()?, 3000)?;
        let size = stream.Size().ok()? as u32;
        if size == 0 || size > 16 << 20 {
            return None;
        }
        let reader = DataReader::CreateDataReader(&stream).ok()?;
        wait(&reader.LoadAsync(size).ok()?.cast::<IAsyncOperation<u32>>().ok()?, 3000)?;
        let mut buf = vec![0u8; size as usize];
        reader.ReadBytes(&mut buf).ok()?;
        Some(buf)
    });
    let _ = tx.send(Msg::Props {
        title: p.Title().map(|h| h.to_string()).unwrap_or_default(),
        artist: p.Artist().map(|h| h.to_string()).unwrap_or_default(),
        app: s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default(),
        art,
    });
    nudge();
}

fn playing(s: &Session) -> bool {
    s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).map(|st| st == Status::Playing).unwrap_or(false)
}

fn send_playback(s: &Session, tx: &Sender<Msg>) {
    let _ = tx.send(Msg::Playback { playing: playing(s) });
    send_timeline(s, tx);
}

fn send_timeline(s: &Session, tx: &Sender<Msg>) {
    let Ok(t) = s.GetTimelineProperties() else { return };
    let start = t.StartTime().map(|x| x.Duration).unwrap_or(0);
    let end = t.EndTime().map(|x| x.Duration).unwrap_or(0) - start;
    let mut pos = t.Position().map(|x| x.Duration).unwrap_or(0) - start;
    let updated = t.LastUpdatedTime().map(|x| x.UniversalTime).unwrap_or(0);
    if playing(s) && updated > 0 {
        pos += (now_ticks() - updated).max(0);
    }
    let end_s = end as f64 / 1e7;
    let pos_s = (pos as f64 / 1e7).clamp(0.0, end_s.max(0.0));
    let _ = tx.send(Msg::Timeline { pos: pos_s, end: end_s });
    nudge();
}

/// Wake the UI thread so the plugin drains its channel.
fn nudge() {
    event::run_on_ui(|| {});
}

type Watched = Arc<Mutex<Option<(Session, [EventRegistrationToken; 3])>>>;

fn attach(mgr: &Manager, watched: &Watched, tx: &Sender<Msg>) {
    let mut w = watched.lock().unwrap();
    if let Some((old, t)) = w.take() {
        let _ = old.RemoveMediaPropertiesChanged(t[0]);
        let _ = old.RemovePlaybackInfoChanged(t[1]);
        let _ = old.RemoveTimelinePropertiesChanged(t[2]);
    }
    let Ok(s) = mgr.GetCurrentSession() else {
        let _ = tx.send(Msg::NoSession);
        nudge();
        return;
    };
    let (a, b, c) = (tx.clone(), tx.clone(), tx.clone());
    let t0 = s.MediaPropertiesChanged(&TypedEventHandler::new(move |s: &Option<Session>, _| {
        if let Some(s) = s {
            send_props(s, &a);
        }
        Ok(())
    }));
    let t1 = s.PlaybackInfoChanged(&TypedEventHandler::new(move |s: &Option<Session>, _| {
        if let Some(s) = s {
            send_playback(s, &b);
        }
        Ok(())
    }));
    let t2 = s.TimelinePropertiesChanged(&TypedEventHandler::new(move |s: &Option<Session>, _| {
        if let Some(s) = s {
            send_timeline(s, &c);
        }
        Ok(())
    }));
    send_props(&s, tx);
    send_playback(&s, tx);
    if let (Ok(t0), Ok(t1), Ok(t2)) = (t0, t1, t2) {
        *w = Some((s, [t0, t1, t2]));
    }
}

fn worker(tx: Sender<Msg>, rx: Receiver<Cmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    // LumiBar starts at sign-in, possibly before the media service answers: retry for a minute
    // rather than leaving media controls dead until the next restart.
    let mgr = (0..12).find_map(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
        Manager::RequestAsync().ok().and_then(|op| wait(&op, 5000))
    });
    let Some(mgr) = mgr else { return };
    let watched: Watched = Arc::new(Mutex::new(None));
    {
        let (w, t) = (watched.clone(), tx.clone());
        let _ = mgr.CurrentSessionChanged(&TypedEventHandler::new(move |m: &Option<Manager>, _| {
            if let Some(m) = m {
                attach(m, &w, &t);
            }
            Ok(())
        }));
    }
    attach(&mgr, &watched, &tx);
    for cmd in rx {
        let Ok(s) = mgr.GetCurrentSession() else { continue };
        let op = match cmd {
            Cmd::Toggle => s.TryTogglePlayPauseAsync(),
            Cmd::Next => s.TrySkipNextAsync(),
            Cmd::Prev => s.TrySkipPreviousAsync(),
            Cmd::Seek(sec) => {
                let start = s.GetTimelineProperties().and_then(|t| t.StartTime()).map(|x| x.Duration).unwrap_or(0);
                s.TryChangePlaybackPositionAsync(start + (sec * 1e7) as i64)
            }
        };
        if let Ok(o) = op {
            let _ = wait(&o, 3000);
        }
    }
}

/// Pause whatever is playing in the current media session (Claude needs you). Own MTA thread,
/// bounded waits; never blocks the caller.
pub fn pause_playing() {
    std::thread::spawn(|| {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let Some(s) = Manager::RequestAsync().ok().and_then(|op| wait(&op, 3000)).and_then(|m| m.GetCurrentSession().ok()) else { return };
        if s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).ok() == Some(Status::Playing) {
            if let Ok(op) = s.TryPauseAsync() {
                let _ = wait(&op, 3000);
            }
        }
    });
}

// ───────────────────────────── model ─────────────────────────────

struct Model {
    has: bool,
    title: String,
    artist: String,
    app: String,
    art: Option<IWICBitmapSource>,
    tint: Color,
    playing: bool,
    pos: f64,
    end: f64,
    at: Instant,
}

impl Model {
    fn position(&self) -> f64 {
        let p = if self.playing { self.pos + self.at.elapsed().as_secs_f64() } else { self.pos };
        if self.end > 0.0 { p.clamp(0.0, self.end) } else { p.max(0.0) }
    }
}

fn app_name(id: &str) -> String {
    if id.contains('!') {
        return crate::apps::display_name(&format!("shell:AppsFolder\\{id}"));
    }
    let stem = id.rsplit(['\\', '/']).next().unwrap_or(id);
    let stem = stem.strip_suffix(".exe").or_else(|| stem.strip_suffix(".EXE")).unwrap_or(stem);
    match stem.to_lowercase().as_str() {
        "msedge" => "Edge".into(),
        "chrome" => "Chrome".into(),
        "firefox" => "Firefox".into(),
        "spotify" => "Spotify".into(),
        _ => {
            let mut c = stem.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
    }
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn ts(ms: i64) -> TimeSpan {
    TimeSpan { Duration: ms * 10_000 }
}

// ───────────────────────────── compact island view ─────────────────────────────

struct Compact {
    root: ContainerVisual,
    art_bg: Fill,
    art: Img,
    note: Label,
    title: Label,
    bars: Vec<Fill>,
    animating: bool,
}

impl Compact {
    fn new() -> Compact {
        let p = palette();
        let root = container();
        let art_bg = Fill::new(p.inner_hover);
        let art = Img::new();
        let note = Label::new(GLYPH_NOTE, Font::icon(12.0), p.subtext, 100.0);
        let title = Label::new("", Font::semibold(13.0), p.text, s(170.0));
        add(&root, &art_bg.visual);
        add(&root, &art.visual);
        add(&root, &note.visual);
        add(&root, &title.visual);
        let bars: Vec<Fill> = (0..4).map(|_| Fill::new(p.accent)).collect();
        for b in &bars {
            add(&root, &b.visual);
        }
        let mut c = Compact { root, art_bg, art, note, title, bars, animating: false };
        c.layout();
        c
    }

    fn metrics(&self) -> (f32, f32, f32) {
        let a = s(26.0).min(island::content_height());
        let h = a.max(self.title.h);
        let bars_w = 4.0 * s(3.0) + 3.0 * s(2.5);
        (a, h, bars_w)
    }

    fn layout(&mut self) {
        let (a, h, _) = self.metrics();
        let y = (h - a) / 2.0;
        self.art_bg.frame(0.0, y, a, a, s(6.0));
        self.art.frame(0.0, y, a, a, s(6.0));
        self.note.pos((a - self.note.w) / 2.0, y + (a - self.note.h) / 2.0);
        let tx = a + s(9.0);
        self.title.pos(tx, (h - self.title.h) / 2.0);
        let bx = tx + self.title.w + s(10.0);
        let bh = s(14.0);
        for (i, b) in self.bars.iter().enumerate() {
            let x = bx + i as f32 * (s(3.0) + s(2.5));
            b.frame(x, (h - bh) / 2.0, s(3.0), bh, s(1.5));
            let _ = b.visual.SetCenterPoint(v3(s(1.5), bh));
        }
    }

    fn refresh(&mut self, m: &Model) {
        let p = palette();
        self.title.set_color(p.text);
        self.title.set_text(if m.title.is_empty() { "Now Playing" } else { &m.title });
        let px = s(26.0);
        self.art.set_image(m.art.as_ref(), px, px);
        self.note.visual.opacity(if m.art.is_some() { 0.0 } else { 1.0 });
        for b in &mut self.bars {
            b.set_color(if m.art.is_some() { mix(m.tint, p.text, if p.dark { 0.45 } else { 0.2 }) } else { p.accent });
        }
        self.layout();
        self.set_animating(m.playing);
    }

    /// Equalizer bars run on the compositor (zero CPU on our side), staggered so they never sync.
    fn set_animating(&mut self, on: bool) {
        if on == self.animating {
            return;
        }
        self.animating = on;
        let prop = HSTRING::from("Scale.Y");
        for (i, b) in self.bars.iter().enumerate() {
            let v: Visual = b.visual.vis();
            let _ = v.StopAnimation(&prop);
            if on {
                if let Ok(anim) = comp().CreateScalarKeyFrameAnimation() {
                    let lo = 0.25 + 0.08 * i as f32;
                    let _ = anim.InsertKeyFrame(0.0, lo);
                    let _ = anim.InsertKeyFrame(0.35, 1.0 - 0.1 * (i % 2) as f32);
                    let _ = anim.InsertKeyFrame(0.7, 0.45);
                    let _ = anim.InsertKeyFrame(1.0, lo);
                    let _ = anim.SetDuration(ts([820, 640, 980, 720][i % 4]));
                    let _ = anim.SetDelayTime(ts(90 * i as i64));
                    let _ = anim.SetIterationBehavior(AnimationIterationBehavior::Forever);
                    let _ = v.StartAnimation(&prop, &anim);
                }
            } else {
                b.visual.scale_xy(1.0, 0.3, s(1.5), s(14.0));
            }
        }
    }
}

impl View for Compact {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        let (a, h, bars_w) = self.metrics();
        (a + s(9.0) + self.title.w + s(10.0) + bars_w, h)
    }
    fn theme_changed(&mut self) {
        self.art_bg.set_color(palette().inner_hover);
        self.note.set_color(palette().subtext);
    }
}

// ───────────────────────────── expanded player ─────────────────────────────

struct Player {
    root: ContainerVisual,
    tint: Fill,
    art_bg: Fill,
    art: Img,
    note: Label,
    title: Label,
    artist: Label,
    app: Label,
    prev: Button,
    play: Button,
    next: Button,
    slider: Slider,
    elapsed: Label,
    remain: Label,
    morph: Spring,
    shown_playing: bool,
    model: Rc<RefCell<Model>>,
    tx: Sender<Cmd>,
    w: f32,
    h: f32,
}

impl Player {
    fn new(model: Rc<RefCell<Model>>, tx: Sender<Cmd>) -> Player {
        let p = palette();
        let root = container();
        let (w, h) = (s(380.0), s(184.0));
        let tint = Fill::new(Color::default());
        let art_bg = Fill::new(p.inner_hover);
        let art = Img::new();
        let note = Label::new(GLYPH_NOTE, Font::icon(30.0), p.subtext, 200.0);
        let text_w = w - s(130.0) - s(18.0);
        let title = Label::new("", Font::display(16.0, 600), p.text, text_w);
        let artist = Label::new("", Font::text(13.0), p.subtext, text_w);
        let app = Label::new("", Font::text(11.5), p.subtext, text_w);
        let mut prev = Button::glyph(GLYPH_PREV, 15.0);
        let mut play = Button::glyph(GLYPH_PLAY, 18.0);
        let mut next = Button::glyph(GLYPH_NEXT, 15.0);
        play.solid = true;
        let slider = Slider::new(0.0, None);
        let elapsed = Label::new("0:00", Font::text(11.0), p.subtext, 120.0);
        let remain = Label::new("0:00", Font::text(11.0), p.subtext, 120.0);
        for v in [&tint.visual, &art_bg.visual, &art.visual, &note.visual, &title.visual, &artist.visual, &app.visual, &elapsed.visual, &remain.visual] {
            add(&root, v);
        }
        for r in [&prev.root, &play.root, &next.root, &slider.root] {
            add(&root, r);
        }
        let pad = s(18.0);
        tint.frame(0.0, 0.0, w, h, 0.0);
        let a = s(96.0);
        art_bg.frame(pad, pad, a, a, s(14.0));
        art.frame(pad, pad, a, a, s(14.0));
        note.pos(pad + (a - note.w) / 2.0, pad + (a - note.h) / 2.0);
        let tx0 = pad + a + s(16.0);
        title.pos(tx0, pad + s(4.0));
        artist.pos(tx0, pad + s(28.0));
        app.pos(tx0, pad + s(48.0));
        let by = pad + s(68.0);
        let (sb, bb) = (s(34.0) as f64, s(42.0) as f64);
        prev.set_rect(Rect::new(tx0 as f64 - s(6.0) as f64, by as f64 + (bb - sb) / 2.0, sb, sb), (sb / 2.0) as f32);
        play.set_rect(Rect::new(tx0 as f64 + sb, by as f64, bb, bb), (bb / 2.0) as f32);
        next.set_rect(Rect::new(tx0 as f64 + sb + bb + s(6.0) as f64, by as f64 + (bb - sb) / 2.0, sb, sb), (sb / 2.0) as f32);
        let mut pl = Player {
            root,
            tint,
            art_bg,
            art,
            note,
            title,
            artist,
            app,
            prev,
            play,
            next,
            slider,
            elapsed,
            remain,
            morph: Spring::new(1.0, motion::BOUNCY),
            shown_playing: false,
            model,
            tx,
            w,
            h,
        };
        pl.slider.set_rect(Rect::new(pad as f64, (pad + a + s(12.0)) as f64, (w - pad * 2.0) as f64, s(12.0) as f64));
        pl.refresh();
        pl
    }

    fn refresh(&mut self) {
        let p = palette();
        let m = self.model.clone();
        let m = m.borrow();
        self.title.set_text(if m.title.is_empty() { "Now Playing" } else { &m.title });
        self.artist.set_text(&m.artist);
        self.app.set_text(&app_name(&m.app));
        let a = s(96.0);
        self.art.set_image(m.art.as_ref(), a, a);
        self.note.visual.opacity(if m.art.is_some() { 0.0 } else { 1.0 });
        self.tint.set_color(if m.art.is_some() { with_alpha(m.tint, if p.dark { 0.30 } else { 0.18 }) } else { Color::default() });
        if m.playing != self.shown_playing {
            self.shown_playing = m.playing;
            if let Content::Glyph(l) = &mut self.play.content {
                l.set_text(if m.playing { GLYPH_PAUSE } else { GLYPH_PLAY });
            }
            // Glyph morph: collapse, then spring back as the new symbol.
            self.morph.snap(0.55);
            self.morph.set_with(1.0, motion::BOUNCY);
        }
        self.update_time(&m);
    }

    fn update_time(&mut self, m: &Model) {
        if self.slider.dragging() {
            return;
        }
        let pos = m.position();
        self.slider.set_value(if m.end > 0.0 { pos / m.end } else { 0.0 });
        self.set_time_labels(pos, m.end);
    }

    fn set_time_labels(&mut self, pos: f64, end: f64) {
        self.elapsed.set_text(&fmt_time(pos));
        self.remain.set_text(&format!("-{}", fmt_time(end - pos)));
        let y = self.slider.rect.bottom() as f32 + s(4.0);
        self.elapsed.pos(self.slider.rect.x as f32, y);
        self.remain.pos(self.slider.rect.right() as f32 - self.remain.w, y);
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

impl View for Player {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        if self.prev.mouse(ev) && up {
            self.send(Cmd::Prev);
        }
        if self.next.mouse(ev) && up {
            self.send(Cmd::Next);
        }
        if self.play.mouse(ev) && up {
            self.send(Cmd::Toggle);
            // Optimistic: the glyph answers instantly, the session confirms shortly after.
            {
                let mut m = self.model.borrow_mut();
                m.pos = m.position();
                m.at = Instant::now();
                m.playing = !m.playing;
            }
            self.refresh();
        }
        if let Some(v) = self.slider.mouse(ev) {
            let end = self.model.borrow().end;
            self.set_time_labels(v * end, end);
            if !self.slider.dragging() && end > 0.0 {
                self.send(Cmd::Seek(v * end));
                let mut m = self.model.borrow_mut();
                m.pos = v * end;
                m.at = Instant::now();
            }
        }
        motion::request_frame();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.prev.tick(dt) | self.play.tick(dt) | self.next.tick(dt) | self.slider.tick(dt);
        if self.morph.step(dt) {
            m = true;
        }
        if let Content::Glyph(l) = &self.play.content {
            l.visual.scale_about(self.morph.f(), l.w / 2.0, l.h / 2.0);
        }
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        self.artist.set_color(p.subtext);
        self.app.set_color(p.subtext);
        self.elapsed.set_color(p.subtext);
        self.remain.set_color(p.subtext);
        self.art_bg.set_color(p.inner_hover);
        self.prev.theme_changed();
        self.play.theme_changed();
        self.next.theme_changed();
        self.slider.theme_changed();
        self.refresh();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Media {
    rx: Receiver<Msg>,
    tx_cmd: Sender<Cmd>,
    model: Rc<RefCell<Model>>,
    compact: Rc<RefCell<Compact>>,
    player: Rc<RefCell<Weak<RefCell<Player>>>>,
    shown: Option<i32>,
}

impl Media {
    fn drain(&mut self) {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            changed = true;
            let mut m = self.model.borrow_mut();
            match msg {
                Msg::Props { title, artist, app, art } => {
                    m.has = true;
                    m.title = title;
                    m.artist = artist;
                    m.app = app;
                    m.art = art.as_deref().and_then(decode_image);
                    m.tint = m.art.as_ref().and_then(average_color).unwrap_or(palette().accent);
                }
                Msg::Playback { playing } => {
                    m.has = true;
                    m.pos = m.position();
                    m.at = Instant::now();
                    m.playing = playing;
                }
                Msg::Timeline { pos, end } => {
                    m.pos = pos;
                    m.end = end;
                    m.at = Instant::now();
                }
                Msg::NoSession => {
                    m.has = false;
                    m.playing = false;
                }
            }
        }
        if !changed {
            return;
        }
        self.compact.borrow_mut().refresh(&self.model.borrow());
        if let Some(p) = self.player.borrow().upgrade() {
            p.borrow_mut().refresh();
        }
        self.publish();
        motion::request_frame();
    }

    fn publish(&mut self) {
        let (has, playing, titled, app) = {
            let m = self.model.borrow();
            (m.has, m.playing, !m.title.is_empty(), m.app.clone())
        };
        // The dock shows which app is playing (dancing bars under its icon).
        crate::dock::set_playing((has && playing && !app.is_empty()).then_some(app));
        let want = match (has && titled, playing) {
            (false, _) => None,
            (true, true) => Some(20),
            (true, false) => Some(10),
        };
        if want == Some(10) && self.shown != Some(10) {
            win::set_timer(TIMER_HIDE, 45_000);
        }
        if want == Some(20) {
            win::kill_timer(TIMER_HIDE);
            let pl = self.player.borrow().upgrade().is_some();
            if pl {
                win::set_timer(TIMER_PROGRESS, 500);
            }
        }
        if want == self.shown {
            return;
        }
        self.shown = want;
        match want {
            None => island::hide("media"),
            Some(pr) => {
                let model = self.model.clone();
                let tx = self.tx_cmd.clone();
                let slot = self.player.clone();
                let compact: ViewRc = self.compact.clone();
                island::show(Activity {
                    key: "media".into(),
                    priority: pr,
                    view: compact,
                    expanded: Some(Rc::new(move || {
                        let p = Rc::new(RefCell::new(Player::new(model.clone(), tx.clone())));
                        *slot.borrow_mut() = Rc::downgrade(&p);
                        win::set_timer(TIMER_PROGRESS, 500);
                        let v: ViewRc = p;
                        v
                    })),
                    duration: None,
                    on_click: None,
                });
            }
        }
    }
}

impl Plugin for Media {
    fn name(&self) -> &'static str {
        "media"
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Run(_) => self.drain(),
            Event::Timer(TIMER_PROGRESS) => match self.player.borrow().upgrade() {
                Some(p) if self.model.borrow().playing => {
                    let m = self.model.clone();
                    p.borrow_mut().update_time(&m.borrow());
                    motion::request_frame();
                }
                _ => win::kill_timer(TIMER_PROGRESS), // closed or paused: no polling
            },
            Event::Timer(TIMER_HIDE) => {
                win::kill_timer(TIMER_HIDE);
                if !self.model.borrow().playing && self.shown.is_some() {
                    self.shown = None;
                    island::hide("media");
                }
            }
            Event::ThemeChanged => {
                self.compact.borrow_mut().theme_changed();
                self.compact.borrow_mut().refresh(&self.model.borrow());
            }
            _ => {}
        }
    }

    fn tick(&mut self, _dt: f64) -> bool {
        self.drain();
        false
    }
}

pub fn create() -> Box<dyn Plugin> {
    let (tx, rx) = channel();
    let (tx_cmd, rx_cmd) = channel();
    let _ = std::thread::Builder::new().name("lumibar-media".into()).spawn(move || worker(tx, rx_cmd));
    let model = Model { has: false, title: String::new(), artist: String::new(), app: String::new(), art: None, tint: palette().accent, playing: false, pos: 0.0, end: 0.0, at: Instant::now() };
    let model = Rc::new(RefCell::new(model));
    Box::new(Media { rx, tx_cmd, model, compact: Rc::new(RefCell::new(Compact::new())), player: Rc::new(RefCell::new(Weak::new())), shown: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time() {
        assert_eq!(fmt_time(0.0), "0:00");
        assert_eq!(fmt_time(65.4), "1:05");
        assert_eq!(fmt_time(3725.0), "1:02:05");
    }

    #[test]
    fn names_apps() {
        assert_eq!(app_name("Spotify.exe"), "Spotify");
        assert_eq!(app_name("MSEdge"), "Edge");
        assert_eq!(app_name("vlc.exe"), "Vlc");
    }
}
