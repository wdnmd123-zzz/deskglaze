//! 正在播放：订阅系统媒体会话事件，不轮询；没有插件用到时线程不启动。
//! 歌词先找本地 lyrics\歌手 - 歌名.lrc；插件写明 lyrics=online 时才联网查询（网易云、QQ 音乐、lrclib.net）并缓存到本地。
use crate::tasks::Pixels;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering::Relaxed};
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::HSTRING;
use windows::Data::Json::JsonObject;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

type Session = GlobalSystemMediaTransportControlsSession;
type Manager = GlobalSystemMediaTransportControlsSessionManager;

#[derive(Clone, Default)]
pub struct Now {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    /// 秒；at 时刻的播放位置
    pos: f64,
    pub dur: f64,
    at: Option<Instant>,
    pub cover: Option<Pixels>,
    /// 换歌或封面更新时递增
    pub rev: u64,
    lyrics: Vec<(f64, String)>,
    /// 封面主色；播放器是否允许拖进度；播放器的应用标识
    pub tone: u32,
    pub seek: bool,
    pub app: String,
}

static NOW: Mutex<Option<Now>> = Mutex::new(None);
static TX: Mutex<Option<Sender<Msg>>> = Mutex::new(None);
static UI: AtomicIsize = AtomicIsize::new(0);
static LYRICS: AtomicBool = AtomicBool::new(false);
static ONLINE: AtomicBool = AtomicBool::new(false);
/// 媒体来源：0 全部，1 忽略浏览器，2 仅网易云音乐
static SOURCE: AtomicU8 = AtomicU8::new(2);

#[derive(PartialEq)]
enum Msg { Session, Props, State, /** 歌词查到了：(歌, 歌词, 时长秒) */ Lyric(String, Vec<(f64, String)>, f64), Seek(f64), Stop }

/// 按启用的插件与媒体来源设置决定是否工作
pub fn want(on: bool, lyrics: bool, online: bool, src: u8, ui: HWND) {
    UI.store(ui.0 as isize, Relaxed);
    let switched = SOURCE.swap(src, Relaxed) != src;
    let more = (lyrics && !LYRICS.swap(lyrics, Relaxed)) | (online && !ONLINE.swap(online, Relaxed)) | switched;
    LYRICS.store(lyrics, Relaxed);
    ONLINE.store(online, Relaxed);
    let mut tx = TX.lock().unwrap();
    match (&*tx, on) {
        (Some(t), false) => { let _ = t.send(Msg::Stop); *tx = None; *NOW.lock().unwrap() = None; }
        (Some(t), true) if more => { let _ = t.send(Msg::Session); }
        (None, true) => {
            let (t, r) = channel();
            let me = t.clone();
            if std::thread::Builder::new().stack_size(512 * 1024).spawn(move || work(me, r)).is_ok() { *tx = Some(t); }
        }
        _ => {}
    }
}

fn is_netease(app: &str) -> bool {
    let a = app.to_lowercase();
    a.contains("cloudmusic") || a.contains("netease")
}

fn is_browser(app: &str) -> bool {
    let a = app.to_lowercase();
    let name = a.rsplit(['\\', '/']).next().unwrap_or(&a);
    let stem = name.split('!').next().unwrap_or(name);
    let stem = stem.strip_suffix(".exe").unwrap_or(stem);
    const EXACT: [&str; 16] = [
        "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc",
        "chromium", "qqbrowser", "360chrome", "360se", "360chromex",
        "sogouexplorer", "quark", "zen", "floorp",
    ];
    EXACT.contains(&stem)
        || a.contains("microsoftedge")
        || a.contains("google.chrome")
        || a.contains("mozilla.firefox")
        || a.contains("bravesoftware")
        || a.contains("operasoftware")
        || a.contains("vivaldi")
        || a.contains("chromium")
}

fn allow_app(src: u8, app: &str) -> bool {
    match src {
        1 => !is_browser(app),
        2 => is_netease(app),
        _ => true,
    }
}

fn session_app(s: &Session) -> String {
    s.SourceAppUserModelId().map(|s| s.to_string()).unwrap_or_default()
}

fn session_playing(s: &Session) -> bool {
    s.GetPlaybackInfo().ok().and_then(|i| i.PlaybackStatus().ok())
        == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
}

/// 按当前媒体来源设置从全部系统媒体会话中挑选目标会话
pub(crate) fn pick_session(m: &Manager) -> Option<Session> {
    let src = SOURCE.load(Relaxed);
    if src == 0 { return m.GetCurrentSession().ok(); }
    let cur = m.GetCurrentSession().ok();
    let cur_app = cur.as_ref().map(session_app).unwrap_or_default();
    let list = m.GetSessions().ok()?;
    let n = list.Size().ok()?;
    let mut fallback: Option<Session> = None;
    let mut playing_pick: Option<Session> = None;
    for i in 0..n {
        let Ok(s) = list.GetAt(i) else { continue };
        let app = session_app(&s);
        if !allow_app(src, &app) { continue; }
        let is_cur = !cur_app.is_empty() && app.eq_ignore_ascii_case(&cur_app);
        if session_playing(&s) {
            if is_cur { return Some(s); }
            if playing_pick.is_none() { playing_pick = Some(s); }
        } else if is_cur || fallback.is_none() {
            fallback = Some(s);
        }
    }
    playing_pick.or(fallback)
}

/// 自检用：假装正在播放
#[cfg(feature = "shot")]
static FAKE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "shot")]
pub fn fake(playing: bool) {
    FAKE.store(true, Relaxed);
    let px: Vec<u8> = (0..64 * 64).flat_map(|i| { let (x, y) = (i % 64, i / 64); [(200 - x * 2) as u8, (60 + y) as u8, (x * 3 + 40) as u8, 255] }).collect();
    *NOW.lock().unwrap() = Some(Now {
        title: if std::env::var_os("DESKGLAZE_DPI").is_some() { "星光旅行" } else { "星光旅行 | icon=x" }.into(), artist: "示例歌手".into(), playing, pos: 62.0, dur: 269.0, at: Some(Instant::now()), cover: Some((64, px)), rev: 7,
        lyrics: vec![(60.0, "这里显示正在唱的歌词".into()), (68.0, "下一句歌词会提前出现在这里".into()), (76.0, "再下一句".into())], tone: 0xC85A3C, seek: true, app: "QQMusic.exe".into(),
    });
    tell();
}

pub fn get<R>(f: impl FnOnce(&Now) -> R) -> Option<R> { NOW.lock().unwrap().as_ref().map(f) }
/// 跳到某处，k 为 0..1
pub fn seek(k: f64) {
    // 先按新位置显示，播放器稍后上报的真实位置会再校正
    if let Some(n) = NOW.lock().unwrap().as_mut() { (n.pos, n.at) = (k * n.dur, Some(Instant::now())); }
    if let Some(t) = &*TX.lock().unwrap() { let _ = t.send(Msg::Seek(k)); } }
pub fn playing() -> bool { get(|n| n.playing).unwrap_or(false) }

impl Now {
    pub fn position(&self) -> f64 {
        let p = self.pos + if self.playing { self.at.map(|a| a.elapsed().as_secs_f64()).unwrap_or(0.0) } else { 0.0 };
        if self.dur > 0.0 { p.clamp(0.0, self.dur) } else { p.max(0.0) }
    }
    pub fn name(&self) -> String { if self.artist.is_empty() { self.title.clone() } else { format!("{} - {}", self.title, self.artist) } }
    /// 全部歌词和正在唱的是第几句
    pub fn lines(&self) -> (&[(f64, String)], Option<usize>) { self.lines_at(self.position()) }
    pub fn lines_at(&self, p: f64) -> (&[(f64, String)], Option<usize>) { (&self.lyrics, self.lyrics.partition_point(|l| l.0 <= p + 0.15).checked_sub(1)) }
    /// (当前这句歌词, 距离下一句的秒数)
    pub fn lyric(&self) -> (Option<&str>, Option<f64>) {
        let p = self.position() + 0.15;
        let i = self.lyrics.partition_point(|l| l.0 <= p);
        (i.checked_sub(1).map(|i| self.lyrics[i].1.as_str()).filter(|s| !s.is_empty()), self.lyrics.get(i).map(|l| l.0 - p))
    }
}
pub fn mmss(s: f64) -> String { format!("{}:{:02}", s as u64 / 60, s as u64 % 60) }

fn tell() { unsafe { let _ = PostMessageW(Some(HWND(UI.load(Relaxed) as _)), crate::WM_NOTE, WPARAM(crate::NOTE_MEDIA), LPARAM(0)); } }

struct Watch { s: Session, app: String, t: [i64; 3] }
impl Watch {
    fn new(s: Session, app: String, tx: &Sender<Msg>) -> Watch {
        let (a, b, c) = (tx.clone(), tx.clone(), tx.clone());
        let t = [
            s.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| { let _ = a.send(Msg::Props); Ok(()) })).unwrap_or(0),
            s.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| { let _ = b.send(Msg::State); Ok(()) })).unwrap_or(0),
            s.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| { let _ = c.send(Msg::State); Ok(()) })).unwrap_or(0),
        ];
        Watch { s, app, t }
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.s.RemoveMediaPropertiesChanged(self.t[0]);
        let _ = self.s.RemovePlaybackInfoChanged(self.t[1]);
        let _ = self.s.RemoveTimelinePropertiesChanged(self.t[2]);
    }
}

fn work(tx: Sender<Msg>, rx: std::sync::mpsc::Receiver<Msg>) {
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
    let Some(m) = Manager::RequestAsync().ok().and_then(|o| o.join().ok()) else { return };
    let (t1, t2) = (tx.clone(), tx.clone());
    let token = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| { let _ = t1.send(Msg::Session); Ok(()) })).unwrap_or(0);
    let token2 = m.SessionsChanged(&TypedEventHandler::new(move |_, _| { let _ = t2.send(Msg::Session); Ok(()) })).unwrap_or(0);
    let mut watch: Option<Watch> = None;
    let mut song = String::new();
    let mut queried: Option<(String, bool)> = None;
    let mut msg = Msg::Session;
    #[allow(unused_assignments)]
    loop {
        // 播放器常一次触发好几个事件，合并处理
        std::thread::sleep(Duration::from_millis(40));
        let (mut props, mut again, mut stop, mut found) = (false, false, false, None);
        for n in std::iter::once(msg).chain(rx.try_iter()) {
            match n {
                Msg::Stop => { stop = true; break; }
                Msg::Session => again = true,
                Msg::Props => props = true,
                Msg::State => {}
                Msg::Lyric(k, v, d) => found = Some((k, v, d)),
                Msg::Seek(k) => if let Some(w) = &watch { let d = get(|n| n.dur).unwrap_or(0.0); let _ = w.s.TryChangePlaybackPositionAsync((k * d * 1e7) as i64).and_then(|o| o.join()); },
            }
        }
        if stop { break; }
        let mut changed = false;
        if again {
            let next = pick_session(&m);
            match (&watch, next) {
                (Some(w), Some(s)) if w.s == s => {}
                (Some(w), Some(s)) => {
                    let app = session_app(&s);
                    let same_app = !app.is_empty() && app.eq_ignore_ascii_case(&w.app);
                    watch = Some(Watch::new(s, app, &tx));
                    if !same_app { song.clear(); queried = None; }
                    props = true;
                    changed = true;
                }
                (None, Some(s)) => {
                    let app = session_app(&s);
                    watch = Some(Watch::new(s, app, &tx));
                    song.clear();
                    queried = None;
                    props = true;
                    changed = true;
                }
                (Some(_), None) => {
                    watch = None;
                    song.clear();
                    queried = None;
                    props = true;
                    changed = true;
                }
                (None, None) => {}
            }
        }
        // 看得见的状态：很多播放器每秒上报一次进度，进度本来就按时间推算，没有别的变化就不必叫界面重画
        let face = || NOW.lock().unwrap().as_ref().map(|n| (n.title.clone(), n.artist.clone(), n.playing, n.seek, n.app.clone(), n.dur, n.rev, n.position()));
        let was = face();
        update(watch.as_ref().map(|w| &w.s), props, &mut song, &mut queried, &tx);
        let now = face();
        let same = !props && !changed && found.is_none() && match (&was, &now) {
            (Some(a), Some(b)) => (&a.0, &a.1, a.2, a.3, &a.4, a.5, a.6) == (&b.0, &b.1, b.2, b.3, &b.4, b.5, b.6) && (a.7 - b.7).abs() < 0.5,
            (None, None) => true,
            _ => false,
        };
        if let (Some((k, v, d)), Some(n)) = (found, NOW.lock().unwrap().as_mut()) {
            if k == song {
                n.lyrics = v;
                if n.dur <= 0.0 && d > 0.0 { n.dur = d; }
            }
        }
        if !same { tell(); }
        msg = match rx.recv() { Ok(Msg::Stop) | Err(_) => break, Ok(n) => n };
    }
    drop(watch);
    let _ = m.RemoveCurrentSessionChanged(token);
    let _ = m.RemoveSessionsChanged(token2);
}

fn update(s: Option<&Session>, props: bool, song: &mut String, queried: &mut Option<(String, bool)>, tx: &Sender<Msg>) {
    #[cfg(feature = "shot")]
    if FAKE.load(Relaxed) { return; }
    let Some(s) = s else { *NOW.lock().unwrap() = None; return };
    let mut n = NOW.lock().unwrap().take().unwrap_or_default();
    let prev_pos = n.position();
    let info = s.GetPlaybackInfo();
    n.playing = info.as_ref().ok().and_then(|i| i.PlaybackStatus().ok()) == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
    n.seek = info.and_then(|i| i.Controls()).and_then(|c| c.IsPlaybackPositionEnabled()).unwrap_or(false);
    n.app = session_app(s);
    let mut has_tl = false;
    if let Ok(t) = s.GetTimelineProperties() {
        let sec = |d: windows::core::Result<windows::Foundation::TimeSpan>| d.map(|d| d.Duration as f64 / 1e7).unwrap_or(0.0);
        let dur = sec(t.EndTime());
        let pos = sec(t.Position());
        let upd = t.LastUpdatedTime().map(|u| u.UniversalTime).unwrap_or(0);
        if dur > 0.0 || pos > 0.0 || upd > 0 {
            has_tl = true;
            n.dur = dur;
            n.pos = pos;
            // 播放器上报位置的时刻可能早于现在，补上差值
            let late = if upd > 0 { (now_filetime() - upd) as f64 / 1e7 } else { 0.0 };
            if n.playing && (0.0..3600.0).contains(&late) { n.pos += late; }
            n.at = Some(Instant::now());
        }
    }
    if !has_tl {
        // 网易云 3.1 等未上报时间轴的播放器：暂停/恢复时保留累计进度不归零
        n.pos = prev_pos;
        n.at = Some(Instant::now());
    }
    if props {
        if let Some(p) = s.TryGetMediaPropertiesAsync().ok().and_then(|o| o.join().ok()) {
            n.title = p.Title().unwrap_or_default().to_string();
            n.artist = p.Artist().unwrap_or_default().to_string();
            let key = format!("{}\n{}", n.artist, n.title);
            let fresh = key != *song;
            if fresh {
                n.lyrics.clear();
                *queried = None;
                if !has_tl {
                    n.pos = 0.0;
                    n.dur = 0.0;
                    n.at = Some(Instant::now());
                }
            }
            if fresh || n.cover.is_none() {
                let c = p.Thumbnail().ok().and_then(|t| cover(&t));
                if fresh || c.is_some() { n.tone = c.as_ref().map(|c| crate::wall::tone(&c.1)).unwrap_or(0); n.cover = c; n.rev += 1; }
            }
            if fresh { *song = key; }
        }
    }
    if !n.title.is_empty() && LYRICS.load(Relaxed) && n.lyrics.is_empty() {
        let want_q = (song.clone(), ONLINE.load(Relaxed));
        if queried.as_ref() != Some(&want_q) {
            *queried = Some(want_q);
            // 联网可能要几秒，另开线程查，不耽误歌名和进度
            let (a, t, d, app, k, tx) = (n.artist.clone(), n.title.clone(), n.dur, n.app.clone(), song.clone(), tx.clone());
            let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
                let (v, dur) = lyrics(&a, &t, d, &app);
                if !v.is_empty() || dur > 0.0 { let _ = tx.send(Msg::Lyric(k, v, dur)); }
            });
        }
    }
    *NOW.lock().unwrap() = (!n.title.is_empty()).then_some(n);
}

fn now_filetime() -> i64 {
    let f = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64
}

fn cover(r: &windows::Storage::Streams::IRandomAccessStreamReference) -> Option<Pixels> {
    use windows::Storage::Streams::*;
    let s = r.OpenReadAsync().ok()?.join().ok()?;
    let n = s.Size().ok()?;
    if n == 0 || n > 8 << 20 { return None; }
    let d = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    d.LoadAsync(n as u32).ok()?.join().ok()?;
    let mut b = vec![0u8; n as usize];
    d.ReadBytes(&mut b).ok()?;
    crate::tasks::image_bytes(&b, 128)
}

// ---------- 歌词 ----------

fn dir() -> PathBuf { crate::config::dir().join("lyrics") }

fn curl(url: &str, referer: &str) -> Option<String> {
    crate::plugin::exec(&format!("curl.exe -sf --max-time 8 -e {referer} \"{url}\""), &crate::config::dir(), 10, 64).ok()
}
/// 比较歌名用：去掉空格和括号里的说明，不分大小写
fn plain(s: &str) -> String {
    let mut deep = 0;
    s.to_lowercase().chars().filter(|c| { match c { '(' | '（' | '[' | '【' => deep += 1, ')' | '）' | ']' | '】' => { deep -= 1; return false; } _ => {} } deep <= 0 && !c.is_whitespace() }).collect()
}
fn best_with_dur(s: &str, artist: &str, title: &str, dur: f64) -> Option<(String, f64)> {
    let (a, t) = (plain(artist), plain(title));
    s.split("\"albumid\":").skip(1).filter_map(|x| {
        let (mid, name) = (json_str(x, "songmid")?, json_str(x, "songname")?);
        let sec: f64 = x.split("\"interval\":").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
        let who = x.split("\"singer\":").nth(1).unwrap_or("").split(']').next().unwrap_or("").split("\"name\":").skip(1).filter_map(|n| json_str(&format!("\"n\":{n}"), "n")).map(|n| plain(&n)).any(|n| !n.is_empty() && (a.contains(&n) || n.contains(&a)));
        let same = plain(&name) == t;
        if !who || !same && !plain(&name).contains(&t) && !t.contains(&plain(&name)) { return None; }
        let off = if dur > 0.0 { (sec - dur).abs() } else { 0.0 };
        Some(((mid, sec), off + if same { 0.0 } else { 20.0 } + if name.to_lowercase() == title.to_lowercase() { 0.0 } else { 2.0 }))
    }).min_by(|a, b| a.1.total_cmp(&b.1)).filter(|b| b.1 < 40.0).map(|b| b.0)
}
/// 搜索结果里最像的一首：歌名、歌手要对得上，时长越接近越好（同名的现场版、翻唱很多）
#[cfg(test)]
fn best(s: &str, artist: &str, title: &str, dur: f64) -> Option<String> {
    best_with_dur(s, artist, title, dur).map(|b| b.0)
}
/// 网易云搜索结果里最像的一首：返回 (歌曲 ID, 时长秒)
fn best_netease(s: &str, artist: &str, title: &str, dur: f64) -> Option<(u64, f64)> {
    let j = JsonObject::Parse(&HSTRING::from(s)).ok()?;
    let songs = j.GetNamedObject(&HSTRING::from("result")).ok()?.GetNamedArray(&HSTRING::from("songs")).ok()?;
    let text = |o: &JsonObject, k: &str| o.GetNamedString(&HSTRING::from(k)).ok().map(|s| s.to_string());
    let (a, t) = (plain(artist), plain(title));
    let mut best: Option<((u64, f64), f64)> = None;
    for i in 0..songs.Size().ok()? {
        let Ok(o) = songs.GetObjectAt(i) else { continue };
        let (Some(id), Some(name)) = (
            o.GetNamedNumber(&HSTRING::from("id")).ok().filter(|v| *v > 0.0).map(|v| v as u64),
            text(&o, "name"),
        ) else { continue };
        let sec = o.GetNamedNumber(&HSTRING::from("duration")).unwrap_or(0.0) / 1000.0;
        let who = o.GetNamedArray(&HSTRING::from("artists")).ok().is_some_and(|arr| {
            (0..arr.Size().unwrap_or(0))
                .filter_map(|k| arr.GetObjectAt(k).ok())
                .filter_map(|x| text(&x, "name"))
                .map(|n| plain(&n))
                .any(|n| !n.is_empty() && (a.contains(&n) || n.contains(&a)))
        });
        let same = plain(&name) == t;
        if !who || !same && !plain(&name).contains(&t) && !t.contains(&plain(&name)) { continue; }
        let off = if dur > 0.0 && sec > 0.0 { (sec - dur).abs() } else { 0.0 };
        let score = off + if same { 0.0 } else { 20.0 } + if name.to_lowercase() == title.to_lowercase() { 0.0 } else { 2.0 };
        if score < 40.0 && best.is_none_or(|b| score < b.1) { best = Some(((id, sec), score)); }
    }
    best.map(|b| b.0)
}
fn netease_lyric(s: &str) -> Option<String> {
    let j = JsonObject::Parse(&HSTRING::from(s)).ok()?;
    let l = j.GetNamedObject(&HSTRING::from("lrc")).ok()?.GetNamedString(&HSTRING::from("lyric")).ok()?.to_string();
    (parse_lrc(&l).len() > 2).then_some(l)
}
/// 网易云音乐公开歌词
fn from_netease(artist: &str, title: &str, dur: f64) -> Option<(String, f64)> {
    let s = curl(&format!("https://music.163.com/api/search/get/web?s={}&type=1&limit=8", enc(&format!("{title} {artist}"))), "https://music.163.com/")?;
    let (id, sec) = best_netease(&s, artist, title, dur)?;
    let l = netease_lyric(&curl(&format!("https://music.163.com/api/song/lyric?id={id}&lv=1&tv=-1"), "https://music.163.com/")?)?;
    Some((l, sec))
}
/// QQ 音乐的公开歌词，中文歌最全
fn from_qq(artist: &str, title: &str, dur: f64) -> Option<(String, f64)> {
    let s = curl(&format!("https://c.y.qq.com/soso/fcgi-bin/client_search_cp?format=json&n=8&p=1&cr=1&w={}", enc(&format!("{title} {artist}"))), "https://y.qq.com/")?;
    let (mid, sec) = best_with_dur(&s, artist, title, dur)?;
    let l = json_str(&curl(&format!("https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg?songmid={}&format=json&nobase64=1", enc(&mid)), "https://y.qq.com/")?, "lyric")?;
    let l = l.replace("&apos;", "'").replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ").replace("&#10;", "\n").replace("&amp;", "&");
    (parse_lrc(&l).len() > 2).then_some((l, sec))
}

fn lyrics(artist: &str, title: &str, dur: f64, app: &str) -> (Vec<(f64, String)>, f64) {
    let name: String = format!("{artist} - {title}").chars().map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '_' } else { c }).take(120).collect();
    let f = dir().join(format!("{name}.lrc"));
    if let Ok(s) = std::fs::read_to_string(&f) { return (parse_lrc(&s), 0.0); }
    if !ONLINE.load(Relaxed) || artist.is_empty() { return (vec![], 0.0); }
    // 参数全部百分号编码，歌名里的引号等字符不会影响命令行
    let got = if is_netease(app) {
        from_netease(artist, title, dur).or_else(|| from_qq(artist, title, dur))
    } else {
        from_qq(artist, title, dur).or_else(|| from_netease(artist, title, dur))
    }.or_else(|| json_str(&curl(&format!("https://lrclib.net/api/get?artist_name={}&track_name={}", enc(artist), enc(title)), "https://lrclib.net/")?, "syncedLyrics").map(|l| (l, 0.0)));
    let Some((l, found_dur)) = got else { return (vec![], 0.0) };
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(f, &l);
    (parse_lrc(&l), found_dur)
}

pub fn enc(s: &str) -> String { s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect() }

/// 从 JSON 中取一个字符串字段
fn json_str(s: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\":");
    let mut c = s[s.find(&k)? + k.len()..].trim_start().strip_prefix('"')?.chars();
    let mut u: Vec<u16> = vec![];
    let mut b = [0; 2];
    loop {
        match c.next()? {
            '"' => return Some(String::from_utf16_lossy(&u)),
            '\\' => match c.next()? {
                'n' => u.push(10),
                'r' | 't' | 'b' | 'f' => u.push(32),
                'u' => { let h: String = c.by_ref().take(4).collect(); u.push(u16::from_str_radix(&h, 16).ok()?); }
                x => u.extend_from_slice(x.encode_utf16(&mut b)),
            },
            x => u.extend_from_slice(x.encode_utf16(&mut b)),
        }
    }
}

fn parse_lrc(s: &str) -> Vec<(f64, String)> {
    let mut v = vec![];
    for l in s.lines() {
        let (mut r, mut at) = (l.trim(), vec![]);
        while let Some((t, rest)) = r.strip_prefix('[').and_then(|x| x.split_once(']')) {
            let Some(x) = t.split_once(':').and_then(|(m, s)| Some(m.parse::<u32>().ok()? as f64 * 60.0 + s.replace(':', ".").parse::<f64>().ok()?)) else { break };
            at.push(x);
            r = rest.trim();
        }
        for t in at { v.push((t, r.to_string())); }
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lrc() {
        let v = parse_lrc("[ar:x]\n[00:01.50]一\n[00:10.00][01:00.0]二\n[00:05]\n乱七八糟");
        assert_eq!(v.iter().map(|x| (x.0, x.1.as_str())).collect::<Vec<_>>(), [(1.5, "一"), (5.0, ""), (10.0, "二"), (60.0, "二")]);
        let n = Now { lyrics: v, pos: 7.0, ..Default::default() };
        assert_eq!(n.lyric().0, None);
        let n = Now { pos: 12.0, ..n };
        assert_eq!(n.lyric().0, Some("二"));
        assert!((n.lyric().1.unwrap() - 47.85).abs() < 0.01);
    }
    #[test]
    fn choose() {
        // 取自真实的搜索结果格式
        let song = |mid: &str, name: &str, sec: u32, who: &str| format!(r#"{{"albumid":1,"albumname":"x","interval":{sec},"singer":[{{"id":1,"mid":"m","name":"{who}","name_hilight":"y"}}],"songid":2,"songmid":"{mid}","songname":"{name}","songname_hilight":"z"}}"#);
        let s = format!("[{}]", [song("live", "三国恋 (Live)", 157, "Tank吕建忠"), song("ok", "三国恋", 246, "Tank吕建忠"), song("cover", "三国恋", 246, "别人")].join(","));
        assert_eq!(best(&s, "Tank吕建忠", "三国恋", 246.2).as_deref(), Some("ok"));
        assert_eq!(best(&s, "Tank吕建忠", "三国恋", 157.0).as_deref(), Some("live"));
        assert_eq!(best(&s, "周杰伦", "三国恋", 246.0), None);
        assert_eq!(best(&s, "Tank吕建忠", "晴天", 246.0), None);
        assert_eq!(plain("晴天 (Live版) "), "晴天");
    }
    #[test]
    fn json() {
        let s = r#"{"id":1,"plainLyrics":null,"syncedLyrics":"[00:01.00] \"a\"\n[00:02.00] \u4f60\ud83d\ude00"}"#;
        assert_eq!(json_str(s, "syncedLyrics").unwrap(), "[00:01.00] \"a\"\n[00:02.00] 你😀");
        assert_eq!(json_str(s, "plainLyrics"), None);
        assert_eq!(json_str(r#"{"a":"断"#, "a"), None);
        assert_eq!(enc("a\"&你"), "a%22%26%E4%BD%A0");
    }
    #[test]
    fn filter() {
        assert!(is_netease("cloudmusic.exe") && is_netease("NetEase.CloudMusic!App") && !is_netease("Chrome"));
        assert!(is_browser("Chrome") && is_browser("msedge.exe") && is_browser("C:\\Program Files\\Mozilla Firefox\\firefox.exe") && is_browser("Microsoft.MicrosoftEdge_8wekyb3d8bbwe!App"));
        assert!(!is_browser("cloudmusic.exe") && !is_browser("QQMusic.exe") && !is_browser("Spotify.exe"));
        assert!(allow_app(0, "Chrome") && allow_app(0, "cloudmusic.exe"));
        assert!(!allow_app(1, "Chrome") && allow_app(1, "cloudmusic.exe"));
        assert!(!allow_app(2, "Chrome") && !allow_app(2, "QQMusic.exe") && allow_app(2, "cloudmusic.exe"));
    }
    #[test]
    fn netease() {
        let s = r#"{"result":{"songs":[{"album":{"name":"我是凡凡呀","artist":{"name":""}},"duration":168865,"artists":[{"name":"迪诺哥"}],"name":"平凡的一天","id":3474526748},{"album":{"name":"平凡的一天"},"duration":276773,"artists":[{"name":"毛不易"}],"name":"平凡的一天","id":569214247},{"album":{"name":"单曲"},"duration":159562,"artists":[{"name":"迪诺哥"},{"name":"MC赵小六"}],"name":"叫我凡凡","id":3474526747}]},"code":200}"#;
        assert_eq!(best_netease(s, "迪诺哥", "平凡的一天", 0.0), Some((3474526748, 168.865)));
        assert_eq!(best_netease(s, "毛不易", "平凡的一天", 0.0), Some((569214247, 276.773)));
        assert_eq!(best_netease(s, "迪诺哥/MC赵小六", "叫我凡凡", 0.0), Some((3474526747, 159.562)));
        assert_eq!(best_netease(s, "周杰伦", "平凡的一天", 0.0), None);
        let ok = r#"{"lrc":{"lyric":"[00:00.00] 作词 : 迪诺哥\n[00:21.78] 第一句\n[00:25.14] 第二句"}}"#;
        let bad = r#"{"lrc":{"lyric":"[00:00.00] 纯音乐，请欣赏"}}"#;
        assert!(netease_lyric(ok).is_some());
        assert!(netease_lyric(bad).is_none());
        assert!(netease_lyric(r#"{"code":200}"#).is_none());
    }
}
