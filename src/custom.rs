//! Your own lists: news sources, study words, distracting sites and the screen-share wallpapers'
//! words and lines. They live in `%APPDATA%\LumiBar\custom.json`; Win+Space → "customize" writes
//! it with the built-in lists and opens it. LumiBar only reads it, and picks up a save by itself.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// A tab of the news card. The first tab is also the morning brief.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NewsTab {
    pub name: String,
    pub feeds: Vec<Feed>,
}

/// An RSS feed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Feed {
    pub name: String,
    pub url: String,
}

/// When a meeting's name has one of `words`, its wallpaper is used, with `line` on it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Share {
    pub words: Vec<String>,
    pub line: String,
    /// Who said the line; empty = nobody shown.
    pub by: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Custom {
    pub news: Vec<NewsTab>,
    /// A window title with one of these offers a Focus session.
    pub study_words: Vec<String>,
    /// Hidden behind the shield during a Focus session (sites or apps).
    pub distractions: Vec<String>,
    pub share_network: Share,
    pub share_map: Share,
    pub share_marble: Share,
}

fn words(s: &str) -> Vec<String> {
    s.split(',').map(str::to_string).collect()
}

impl Default for Custom {
    fn default() -> Self {
        let tab = |name: &str, feeds: &[(&str, &str)]| NewsTab { name: name.into(), feeds: feeds.iter().map(|(n, u)| Feed { name: (*n).into(), url: (*u).into() }).collect() };
        let share = |w: &str, line: &str, by: &str| Share { words: words(w), line: line.into(), by: by.into() };
        Custom {
            news: vec![
                tab("Business", &[("BusinessLine", "https://www.thehindubusinessline.com/feeder/default.rss"), ("Mint", "https://www.livemint.com/rss/companies")]),
                tab("Markets & Finance", &[("BusinessLine", "https://www.thehindubusinessline.com/markets/feeder/default.rss"), ("Mint", "https://www.livemint.com/rss/markets"), ("ET", "https://economictimes.indiatimes.com/markets/rssfeeds/1977021501.cms")]),
                tab("Tech", &[("BusinessLine", "https://www.thehindubusinessline.com/info-tech/feeder/default.rss"), ("Mint", "https://www.livemint.com/rss/technology"), ("ET", "https://economictimes.indiatimes.com/tech/rssfeeds/13357270.cms")]),
            ],
            study_words: words("study,exam,pyq,syllabus,lecture,assignment,homework,revision,chapter,unit ,quiz,practice,tutorial,notes"),
            distractions: words("YouTube,Instagram,Facebook,Netflix,Reddit,TikTok,Twitch,X,Twitter"),
            share_network: share("ieee,tech,workshop,hackathon,ai,ml,code,coding,research,paper,webinar,conference,robotics,data,cloud,cyber", "The best way to predict the future is to invent it.", "Alan Kay"),
            share_map: share("mba,case,class,finance,marketing,strategy,presentation,group,assignment,viva,economics,accounts,hr,operations,management,interview,lecture", "The essence of strategy is choosing what not to do.", "Michael Porter"),
            share_marble: share("demo,client,erp,pitch,sales,startup,investor,customer,proposal,deal,stone,marble,granite,factory,product", "Rock solid. Literally.", ""),
        }
    }
}

/// The lists in `text`, tidied: blank words would match every title, and the news card needs a
/// tab and has room for five.
fn parse(text: &str) -> Result<Custom, String> {
    let mut c: Custom = serde_json::from_str(text.trim_start_matches('\u{FEFF}')).map_err(|e| e.to_string())?;
    for list in [&mut c.study_words, &mut c.distractions, &mut c.share_network.words, &mut c.share_map.words, &mut c.share_marble.words] {
        list.retain(|w| !w.trim().is_empty());
    }
    if let Some(f) = c.news.iter().flat_map(|t| &t.feeds).find(|f| !f.url.starts_with("https://")) {
        return Err(format!("the news address of \u{201C}{}\u{201D} must start with https://", f.name));
    }
    c.news.truncate(5);
    if c.news.is_empty() {
        c.news = Custom::default().news;
    }
    Ok(c)
}

fn file() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("custom.json")
}

static CACHE: Mutex<Option<(Option<SystemTime>, Arc<Custom>)>> = Mutex::new(None);

/// The lists as saved now (any thread). A file with a mistake keeps the last good lists and says so.
pub fn get() -> Arc<Custom> {
    if cfg!(test) {
        return Arc::default(); // not this PC's own lists
    }
    let at = std::fs::metadata(file()).and_then(|m| m.modified()).ok();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, c)) = cache.as_ref() {
        if *t == at {
            return c.clone();
        }
    }
    let last = cache.take().map(|(_, c)| c);
    let c = match at.and_then(|_| std::fs::read_to_string(file()).ok()).map(|t| parse(&t)) {
        None => Arc::default(),
        Some(Ok(c)) => Arc::new(c),
        Some(Err(why)) => {
            crate::dlog(&format!("custom.json: {why}"));
            crate::event::run_on_ui(move || crate::plugins::say("custom.json has a mistake", &why));
            last.unwrap_or_default()
        }
    };
    *cache = Some((at, c.clone()));
    c
}

/// Open the lists in Notepad, written out first if they never were.
pub fn open() {
    let f = file();
    if !f.exists() {
        if let Ok(j) = serde_json::to_vec_pretty(&Custom::default()) {
            let _ = crate::theme::write_atomic(&f, &j);
        }
    }
    let _ = std::process::Command::new("notepad.exe").arg(f).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_survive_a_round_trip_and_mistakes_are_reported() {
        let d = Custom::default();
        assert_eq!(parse(&serde_json::to_string_pretty(&d).unwrap()).unwrap(), d);
        // Only what you change has to be there.
        let c = parse(r#"{"study_words": ["thesis", " "], "news": []}"#).unwrap();
        assert_eq!(c.study_words, ["thesis"]);
        assert_eq!((c.news, c.distractions), (d.news, d.distractions));
        assert!(parse(r#"{"study_word": []}"#).unwrap_err().contains("study_word"), "a misspelt name is a mistake");
        assert!(parse("{\n \"news\": [,]}").unwrap_err().contains("line 2"));
        assert!(parse(r#"{"news":[{"name":"A","feeds":[{"name":"B","url":"file:///c:/x"}]}]}"#).unwrap_err().contains("https"));
    }
}
