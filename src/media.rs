//! 正在播放：订阅系统媒体会话事件，不轮询；没有插件用到时线程不启动。
//! 歌词先找本地 lyrics\歌手 - 歌名.lrc；插件写明 lyrics=online 时才联网查询（网易云、QQ 音乐、lrclib.net）并缓存到本地。
use crate::tasks::Pixels;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU8, Ordering::Relaxed};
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
    pub song_id: u64,
    pub exact: bool,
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
    /// 播放器说这是视频。浏览器总说是音乐，分不出来
    pub video: bool,
}

static NOW: Mutex<Option<Now>> = Mutex::new(None);
static TX: Mutex<Option<Sender<Msg>>> = Mutex::new(None);
static UI: AtomicIsize = AtomicIsize::new(0);
static LYRICS: AtomicBool = AtomicBool::new(false);
static ONLINE: AtomicBool = AtomicBool::new(false);
/// 媒体来源：0 全部，1 忽略浏览器，2 仅网易云音乐
static SOURCE: AtomicU8 = AtomicU8::new(2);
/// 用户自定义歌词时间偏移（毫秒；正数提前、负数延后）
static LYRIC_OFFSET_MS: AtomicI32 = AtomicI32::new(0);
/// 网易云日志事件相比实际出声和客户端歌词滚动提前约 80ms，默认抵消掉
const ELOG_LYRIC_LEAD: f64 = -0.08;

/// 设置全局歌词时间偏移（毫秒，限制在 -5000..=5000）
pub fn set_lyric_offset(ms: i32) {
    LYRIC_OFFSET_MS.store(ms.clamp(-5000, 5000), Relaxed);
}

#[derive(PartialEq)]
enum Msg { Session, Props, State, /** 歌词查到了：(歌, 歌曲ID, 歌词, 时长秒) */ Lyric(String, u64, Vec<(f64, String)>, f64), Seek(f64), Stop }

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
        lyrics: vec![(60.0, "这里显示正在唱的歌词".into()), (68.0, "下一句歌词会提前出现在这里".into()), (76.0, "再下一句".into())], tone: 0xC85A3C, seek: true, app: "QQMusic.exe".into(), video: false,
        ..Default::default()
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
    fn lyric_pos_with(&self, pos: f64, offset_ms: i32) -> f64 {
        pos + if self.exact { ELOG_LYRIC_LEAD } else { 0.15 } + offset_ms as f64 / 1000.0
    }
    pub fn lyric_pos_at(&self, pos: f64) -> f64 { self.lyric_pos_with(pos, LYRIC_OFFSET_MS.load(Relaxed)) }
    pub fn lyric_pos(&self) -> f64 { self.lyric_pos_at(self.position()) }
    /// 全部歌词和正在唱的是第几句
    pub fn lines(&self) -> (&[(f64, String)], Option<usize>) { self.lines_at(self.position()) }
    pub fn lines_at(&self, p: f64) -> (&[(f64, String)], Option<usize>) {
        let t = self.lyric_pos_at(p);
        (&self.lyrics, self.lyrics.partition_point(|l| l.0 <= t).checked_sub(1))
    }
    /// (当前这句歌词, 距离下一句的秒数)
    pub fn lyric(&self) -> (Option<&str>, Option<f64>) {
        let p = self.lyric_pos();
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
    let mut queried: Option<(String, u64, bool)> = None;
    let mut elog = ElogReader::new();
    let mut elog_pending = false;
    let mut msg = Some(Msg::Session);
    loop {
        // 播放器常一次触发好几个事件，合并处理
        std::thread::sleep(Duration::from_millis(40));
        let (mut props, mut again, mut stop, mut found) = (false, false, false, None);
        for n in msg.take().into_iter().chain(rx.try_iter()) {
            match n {
                Msg::Stop => { stop = true; break; }
                Msg::Session => again = true,
                Msg::Props => props = true,
                Msg::State => {}
                Msg::Lyric(k, sid, v, d) => found = Some((k, sid, v, d)),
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
        let face = || NOW.lock().unwrap().as_ref().map(|n| (n.title.clone(), n.artist.clone(), n.song_id, n.playing, (n.seek, n.video), n.app.clone(), n.dur, n.rev, n.position()));
        let was = face();
        let (has_tl, el_dirty) = update(watch.as_ref().map(|w| &w.s), props, &mut song, &mut queried, &mut elog, &tx);
        let elog_changed = std::mem::take(&mut elog_pending) | el_dirty;
        let now = face();
        let same = !props && !changed && !elog_changed && found.is_none() && match (&was, &now) {
            (Some(a), Some(b)) => (&a.0, &a.1, a.2, a.3, a.4, &a.5, a.6, a.7) == (&b.0, &b.1, b.2, b.3, b.4, &b.5, b.6, b.7) && (a.8 - b.8).abs() < 0.15,
            (None, None) => true,
            _ => false,
        };
        if let (Some((k, sid, v, d)), Some(n)) = (found, NOW.lock().unwrap().as_mut()) {
            if (sid != 0 && sid == n.song_id) || (k == song && (sid == 0 || n.song_id == 0)) {
                n.lyrics = v;
                if n.dur <= 0.0 && d > 0.0 { n.dur = d; }
            }
        }
        if !same { tell(); }
        loop {
            let need_elog = watch.as_ref().is_some_and(|w| is_netease(&w.app)) && !has_tl;
            if !need_elog {
                msg = match rx.recv() { Ok(Msg::Stop) | Err(_) => return cleanup(watch, &m, token, token2), Ok(n) => Some(n) };
                break;
            }
            match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(Msg::Stop) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return cleanup(watch, &m, token, token2),
                Ok(n) => { msg = Some(n); break; }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let dirty = elog.poll();
                    let drift = elog.state().zip(NOW.lock().unwrap().as_ref()).is_some_and(|(es, n)| {
                        let ok = es.live || es.title.is_empty() || n.title.is_empty() || same_song(&n.title, &es.title);
                        ok && (es.song_id != 0 && es.song_id != n.song_id
                            || (es.live && !es.title.is_empty() && !same_song(&n.title, &es.title))
                            || es.playing != n.playing
                            || (es.pos_sec - n.position()).abs() >= 0.15)
                    });
                    if dirty || drift { elog_pending = true; msg = None; break; }
                }
            }
        }
    }
    cleanup(watch, &m, token, token2);
}

fn cleanup(watch: Option<Watch>, m: &Manager, token: i64, token2: i64) {
    drop(watch);
    let _ = m.RemoveCurrentSessionChanged(token);
    let _ = m.RemoveSessionsChanged(token2);
}

fn update(s: Option<&Session>, props: bool, song: &mut String, queried: &mut Option<(String, u64, bool)>, elog: &mut ElogReader, tx: &Sender<Msg>) -> (bool, bool) {
    #[cfg(feature = "shot")]
    if FAKE.load(Relaxed) { return (true, false); }
    let Some(s) = s else { *NOW.lock().unwrap() = None; return (false, false) };
    let mut n = NOW.lock().unwrap().take().unwrap_or_default();
    let prev_pos = n.position();
    let info = s.GetPlaybackInfo();
    n.playing = info.as_ref().ok().and_then(|i| i.PlaybackStatus().ok()) == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
    n.video = info.as_ref().ok().and_then(|i| i.PlaybackType().ok()).and_then(|t| t.Value().ok()) == Some(windows::Media::MediaPlaybackType::Video);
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
    let mut elog_dirty = false;
    n.exact = false;
    if is_netease(&n.app) && !has_tl {
        elog_dirty = elog.poll();
    }
    if props {
        if let Some(p) = s.TryGetMediaPropertiesAsync().ok().and_then(|o| o.join().ok()) {
            let title = p.Title().unwrap_or_default().to_string();
            let artist = p.Artist().unwrap_or_default().to_string();
            let elog_newer = is_netease(&n.app) && !has_tl && elog.state().is_some_and(|es| {
                es.live && !es.title.is_empty() && !title.is_empty() && !same_song(&title, &es.title)
            });
            if !elog_newer {
                let prev_title = n.title.clone();
                n.title = title;
                n.artist = artist;
                let key = format!("{}\n{}", n.artist, n.title);
                let fresh = key != *song;
                let same_track = !prev_title.is_empty() && !n.title.is_empty() && same_song(&prev_title, &n.title);
                if fresh && !same_track {
                    n.lyrics.clear();
                    n.song_id = 0;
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
    }
    if is_netease(&n.app) && !has_tl {
        if let Some(es) = elog.state() {
            let matched = es.live || n.title.is_empty() || es.title.is_empty() || same_song(&n.title, &es.title);
            if matched {
                let track_changed = (es.song_id != 0 && n.song_id != es.song_id)
                    || (es.live && !es.title.is_empty() && !same_song(&n.title, &es.title));
                if track_changed {
                    if es.song_id != 0 { n.song_id = es.song_id; }
                    if !es.title.is_empty() {
                        if !same_song(&n.title, &es.title) {
                            n.cover = None;
                            n.tone = 0;
                            n.rev += 1;
                        }
                        n.title = es.title;
                        n.artist = es.artist;
                        *song = format!("{}\n{}", n.artist, n.title);
                    }
                    n.lyrics.clear();
                    *queried = None;
                    n.dur = 0.0;
                    elog_dirty = true;
                } else if n.title.is_empty() && !es.title.is_empty() {
                    n.title = es.title;
                    n.artist = es.artist;
                    *song = format!("{}\n{}", n.artist, n.title);
                }
                n.pos = es.pos_sec;
                n.exact = true;
                if es.dur_sec > 0.0 { n.dur = es.dur_sec; }
                n.playing = es.playing;
                n.at = Some(Instant::now());
            }
        }
    }
    if !n.title.is_empty() && LYRICS.load(Relaxed) && n.lyrics.is_empty() {
        let want_q = (song.clone(), n.song_id, ONLINE.load(Relaxed));
        if queried.as_ref() != Some(&want_q) {
            *queried = Some(want_q);
            // 联网可能要几秒，另开线程查，不耽误歌名和进度
            let (a, t, d, app, sid, k, tx) = (n.artist.clone(), n.title.clone(), n.dur, n.app.clone(), n.song_id, song.clone(), tx.clone());
            let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
                let (v, dur) = lyrics(&a, &t, d, &app, sid);
                if !v.is_empty() || dur > 0.0 { let _ = tx.send(Msg::Lyric(k, sid, v, dur)); }
            });
        }
    }
    *NOW.lock().unwrap() = (!n.title.is_empty()).then_some(n);
    (has_tl, elog_dirty)
}

fn now_filetime() -> i64 {
    let f = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64
}

// ---------- 网易云本地事件日志（cloudmusic.elog） ----------

const ELOG_DEC: [u8; 256] = {
    let mut dec = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let high = (b >> 4) & 0x0F;
        let low = b & 0x0F;
        let nibble = (high ^ ((low + 8) & 0x0F)) & 0x0F;
        dec[b] = ((nibble << 4) | ((b >> 6) << 2) | ((!high) & 3)) as u8;
        b += 1;
    }
    dec
};
const ELOG_NL: u8 = {
    let mut b = 0usize;
    let mut nl = 0u8;
    while b < 256 {
        if ELOG_DEC[b] == b'\n' { nl = b as u8; break; }
        b += 1;
    }
    nl
};

const MARK_TRACK_PLAY: &str = "\"playOneTrackInPlayingList\"";
const MARK_TRACK_PRIV: &str = "\"checkPlayPrivilege\"";
const MARK_STARTED: &str = "native播放资源load完成，开始播放";
const MARK_META_PLAY: &str = "\"nativePlay\"";
const MARK_META_CUR: &str = "\"refreshCurPlaying\"";
const MARK_STATE: &str = "\"native播放state\"";
const MARK_SEEK: &str = "\"setPlayingPosition\"";
const MARK_LEAVE_BUF: &str = "Leave buffering!";
const MARK_SMTC_TITLE: &str = "[SMTCWrapper] SMTC title=";
const MARK_END: &str = "\"onPlayEnd handle reason\"";
const MARK_EXIT_APP: &str = "exitApp";

fn civil_ms(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    let y = y - if mo <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = mo + if mo > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400_000 + (h * 3600 + mi * 60 + s) * 1000
}

fn now_local_ms() -> i64 {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    civil_ms(t.wYear as i64, t.wMonth as i64, t.wDay as i64, t.wHour as i64, t.wMinute as i64, t.wSecond as i64) + t.wMilliseconds as i64
}

fn uptime_ms() -> i64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() as i64 }
}

fn floor_char(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() { return s.len(); }
    while idx > 0 && !s.is_char_boundary(idx) { idx -= 1; }
    idx
}

fn same_song(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.chars().filter(|c| !c.is_whitespace()).flat_map(|c| c.to_lowercase()).collect::<String>();
    let (a, b) = (norm(a), norm(b));
    a.is_empty() || b.is_empty() || a == b || a.contains(&b) || b.contains(&a)
}

fn json_num_str(s: &str, key: &str) -> Option<f64> {
    if let Some(v) = json_str(s, key) {
        if let Ok(n) = v.trim().parse::<f64>() { return Some(n); }
    }
    let k = format!("\"{key}\":");
    let mut rest = s;
    while let Some(pos) = rest.find(&k) {
        let after = rest[pos + k.len()..].trim_start();
        let num_s: String = after.chars().take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
        if let Ok(n) = num_s.parse::<f64>() { return Some(n); }
        rest = &rest[pos + k.len()..];
    }
    None
}

fn parse_elog_header(line: &str, now_tick: i64, now_wall: i64) -> Option<(u32, i64, &str)> {
    let inner = line.strip_prefix('[')?;
    let end = inner.find(']')?;
    let head = &inner[..end];
    let mut parts = head.split(':');
    let pid = parts.next()?.parse::<u32>().ok()?;
    let _tid = parts.next()?.parse::<u32>().ok()?;
    let date_part = parts.next()?;
    if !date_part.contains('/') { return None; }
    let uptime = parts.next()?.parse::<i64>().ok()?;
    let _level = parts.next()?;
    let _src = parts.next()?;
    let rest = &inner[end + 1..];
    let trimmed = rest.trim_start_matches(' ');
    let mut t = uptime;
    if trimmed.len() >= 21 {
        let b = trimmed.as_bytes();
        if b[0] == b'[' && b[5] == b'-' && b[8] == b'-' && b[11] == b' ' && b[14] == b':' && b[17] == b':' && b[20] == b']' {
            let p = |a: usize, z: usize| std::str::from_utf8(&b[a..z]).ok()?.parse::<i64>().ok();
            if let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (p(1, 5), p(6, 8), p(9, 11), p(12, 14), p(15, 17), p(18, 20)) {
                let wall_age = now_wall - civil_ms(y, mo, d, h, mi, se);
                let tick_age = now_tick - uptime;
                if (wall_age - tick_age).abs() > 5000 { t = now_tick - wall_age; }
            }
        }
    }
    Some((pid, t, rest))
}

fn parse_proc_exit(rest: &str) -> Option<u32> {
    let after = rest.split("Process ").nth(1)?;
    let num: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if num.is_empty() || !after[num.len()..].starts_with(" exited") { return None; }
    num.parse().ok()
}

fn parse_num_after_comma(s: &str) -> Option<f64> {
    let after = s.trim_start().strip_prefix(',')?.trim_start();
    let num: String = after.chars().take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
    num.parse().ok()
}

fn parse_smtc_title(rest: &str) -> Option<(String, String)> {
    let body = rest.split(MARK_SMTC_TITLE).nth(1)?.trim_end_matches(['\r', '\n']);
    let (title, artist) = body.split_once(", artist=").unwrap_or((body, ""));
    let title = title.trim();
    if title.is_empty() { return None; }
    Some((title.to_string(), artist.trim().to_string()))
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ElogTrack { song_id: u64, title: String, artist: String, dur_ms: u64 }

#[derive(Clone, Debug, PartialEq)]
struct ElogState { song_id: u64, title: String, artist: String, dur_sec: f64, pos_sec: f64, playing: bool, live: bool }

fn extract_elog_track(text: &str) -> Option<ElogTrack> {
    let head = &text[..floor_char(text, 6000)];
    let song_id = json_num_str(head, "id").filter(|v| *v > 0.0).map(|v| v as u64)?;
    let title = json_str(head, "name").filter(|s| !s.is_empty())?;
    let artist = head.find("\"artists\"")
        .and_then(|i| head[i..].find('[').map(|j| i + j))
        .and_then(|i| head[i..].find('{').map(|j| i + j))
        .and_then(|i| json_str(&head[i..floor_char(head, i + 400)], "name"))
        .unwrap_or_default();
    let dur_ms = json_num_str(head, "duration").filter(|v| *v > 0.0).map(|v| v as u64).unwrap_or(0);
    Some(ElogTrack { song_id, title, artist, dur_ms })
}

struct ElogReader {
    path: Option<PathBuf>,
    offset: u64,
    carry: Vec<u8>,
    track: Option<ElogTrack>,
    anchor: Option<(i64, f64)>,
    pausing: bool,
    ended: bool,
    pending_meta: Option<ElogTrack>,
    app_pid: u32,
    last_track_start_at: i64,
    just_started: bool,
    just_sought: Option<(i64, f64)>,
    live: bool,
    pending_smtc: Option<(String, String)>,
}

impl ElogReader {
    fn new() -> ElogReader {
        let path = std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("NetEase").join("CloudMusic").join("cloudmusic.elog"));
        let mut r = ElogReader {
            path, offset: 0, carry: vec![], track: None, anchor: None,
            pausing: true, ended: false, pending_meta: None, app_pid: 0, last_track_start_at: 0,
            just_started: false, just_sought: None, live: false, pending_smtc: None,
        };
        if r.path.as_ref().is_some_and(|p| p.exists()) { r.preload(); }
        r
    }

    fn reset(&mut self) {
        self.track = None;
        self.anchor = None;
        self.pending_meta = None;
        self.pausing = true;
        self.ended = false;
        self.just_started = false;
        self.just_sought = None;
        self.live = false;
        self.pending_smtc = None;
    }

    fn read_slice(path: &PathBuf, start: u64, len: usize) -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(path).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; len];
        let n = f.read(&mut buf).ok()?;
        buf.truncate(n);
        Some(buf)
    }

    fn decode_in_place(buf: &mut [u8]) {
        for b in buf { *b = ELOG_DEC[*b as usize]; }
    }

    fn preload(&mut self) {
        let Some(path) = self.path.clone() else { return };
        let Ok(meta) = std::fs::metadata(&path) else { self.reset(); self.offset = 0; self.carry.clear(); return };
        let size = meta.len();
        let (now_tick, now_wall) = (uptime_ms(), now_local_ms());
        let mut text = String::new();
        for limit in [4u64 << 20, 32u64 << 20] {
            let take = size.min(limit) as usize;
            let Some(mut raw) = Self::read_slice(&path, size - take as u64, take) else { return };
            Self::decode_in_place(&mut raw);
            let mut s = String::from_utf8_lossy(&raw).into_owned();
            if (take as u64) < size {
                if let Some(nl) = s.find('\n') { s.drain(..=nl); } else { s.clear(); }
            }
            let cut = s.rfind(MARK_TRACK_PLAY).into_iter().chain(s.rfind(MARK_TRACK_PRIV)).max();
            if let Some(c) = cut {
                let start = s[..c].rfind('\n').map_or(0, |i| i + 1);
                text = s[start..].to_string();
                break;
            }
            text = s;
            if (take as u64) >= size { break; }
        }
        self.reset();
        self.offset = size;
        self.carry.clear();
        self.replay_text(&text, now_tick, now_wall);
        self.live = false;
    }

    fn poll(&mut self) -> bool {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::windows::fs::OpenOptionsExt;
        let Some(path) = self.path.clone() else { return false };
        let Ok(mut f) = std::fs::OpenOptions::new().read(true).share_mode(7).open(&path) else {
            let had = self.track.is_some();
            self.reset();
            self.offset = 0;
            self.carry.clear();
            return had;
        };
        let Ok(size) = f.seek(SeekFrom::End(0)) else { return false };
        if size < self.offset {
            drop(f);
            self.preload();
            return true;
        }
        if size == self.offset { return false; }
        let len = (size - self.offset).min(16 << 20) as usize;
        if f.seek(SeekFrom::Start(self.offset)).is_err() { return false; }
        let mut chunk = vec![0u8; len];
        let Ok(n) = f.read(&mut chunk) else { return false };
        chunk.truncate(n);
        self.offset += chunk.len() as u64;
        self.carry.extend_from_slice(&chunk);
        let Some(last_nl) = self.carry.iter().rposition(|&b| b == ELOG_NL) else {
            if self.carry.len() > (1 << 20) { self.carry.clear(); }
            return false;
        };
        let mut complete = self.carry.drain(..=last_nl).collect::<Vec<u8>>();
        Self::decode_in_place(&mut complete);
        let text = String::from_utf8_lossy(&complete);
        let dirty = self.replay_text(&text, uptime_ms(), now_local_ms());
        if dirty { self.live = true; }
        dirty
    }

    fn replay_text(&mut self, text: &str, now_tick: i64, now_wall: i64) -> bool {
        let mut dirty = false;
        for line in text.split('\n') {
            if !line.starts_with('[') { continue; }
            if self.apply_line(line, now_tick, now_wall) { dirty = true; }
        }
        dirty
    }

    fn position_at(&self, tick_ms: i64) -> f64 {
        let Some((at, base)) = self.anchor else { return 0.0 };
        let delta = if self.pausing { 0.0 } else { (tick_ms - at).max(0) as f64 };
        let pos = (base + delta).max(0.0);
        let dur = self.track.as_ref().map(|t| t.dur_ms as f64).unwrap_or(0.0);
        if dur > 0.0 { pos.min(dur) } else { pos }
    }

    fn apply_line(&mut self, line: &str, now_tick: i64, now_wall: i64) -> bool {
        let Some((pid, t, rest)) = parse_elog_header(line, now_tick, now_wall) else { return false };
        if pid != 0 { self.app_pid = pid; }
        if rest.contains(MARK_TRACK_PLAY) || rest.contains(MARK_TRACK_PRIV) {
            let Some(i) = rest.find('{') else { return false };
            let Some(raw) = extract_elog_track(&rest[i..]) else { return false };
            let same = self.track.as_ref().is_some_and(|x| x.song_id == raw.song_id);
            let dup = same && self.last_track_start_at > 0 && (t - self.last_track_start_at).abs() < 1500;
            self.pending_smtc = None;
            self.track = Some(raw);
            if !dup {
                self.anchor = Some((t, 0.0));
                self.pausing = false;
                self.ended = false;
                self.just_started = true;
                self.just_sought = None;
            }
            self.last_track_start_at = t;
            return !dup;
        }
        if rest.contains(MARK_SMTC_TITLE) {
            let Some((title, artist)) = parse_smtc_title(rest) else { return false };
            if let Some(cur) = self.track.as_mut().filter(|x| x.title.is_empty()) {
                cur.title = title;
                if cur.artist.is_empty() { cur.artist = artist; }
                return true;
            }
            self.pending_smtc = Some((title, artist));
            return false;
        }
        if rest.contains(MARK_STARTED) {
            let sid = json_num_str(rest, "songId").filter(|v| *v > 0.0).map(|v| v as u64).unwrap_or(0);
            let dur = json_num_str(rest, "songDuration").filter(|v| *v > 0.0).map(|v| v as u64).unwrap_or(0);
            let pm = self.pending_meta.take();
            if sid != 0 && self.track.as_ref().is_none_or(|x| x.song_id != sid) {
                self.track = Some(match pm.as_ref().filter(|p| p.song_id == sid) {
                    Some(p) => p.clone(),
                    None => ElogTrack { song_id: sid, title: String::new(), artist: String::new(), dur_ms: 0 },
                });
            }
            if let (Some(p), Some(cur)) = (pm, self.track.as_mut()) {
                if cur.song_id == p.song_id {
                    if cur.title.is_empty() { cur.title = p.title; }
                    if cur.artist.is_empty() { cur.artist = p.artist; }
                    if cur.dur_ms == 0 { cur.dur_ms = p.dur_ms; }
                }
            }
            if let Some(cur) = self.track.as_mut() {
                if cur.title.is_empty() {
                    if let Some((title, artist)) = self.pending_smtc.take() {
                        cur.title = title;
                        if cur.artist.is_empty() { cur.artist = artist; }
                    }
                }
                if dur > 0 && cur.dur_ms == 0 { cur.dur_ms = dur; }
            }
            self.anchor = Some((t, 0.0));
            self.pausing = false;
            self.ended = false;
            self.just_started = true;
            self.just_sought = None;
            return true;
        }
        if rest.contains(MARK_META_PLAY) || rest.contains(MARK_META_CUR) {
            let Some(i) = rest.find('{') else { return false };
            let Some(raw) = extract_elog_track(&rest[i..]) else { return false };
            if let Some(cur) = self.track.as_mut().filter(|x| x.song_id == raw.song_id) {
                if cur.title.is_empty() { cur.title = raw.title; }
                if cur.artist.is_empty() { cur.artist = raw.artist; }
                if cur.dur_ms == 0 { cur.dur_ms = raw.dur_ms; }
            } else {
                self.pending_meta = Some(raw);
            }
            return false;
        }
        if let Some(idx) = rest.find(MARK_STATE) {
            let Some(st) = parse_num_after_comma(&rest[idx + MARK_STATE.len()..]).map(|v| v as i64) else { return false };
            if st == 1 && self.just_started && self.anchor.is_some_and(|(at, base)| base == 0.0 && (t - at).abs() < 1500) {
                self.anchor = Some((t, 0.0));
            } else {
                let pos = self.position_at(t);
                self.anchor = Some((t, pos));
            }
            self.just_started = false;
            self.just_sought = None;
            self.pausing = st == 2;
            if !self.pausing { self.ended = false; }
            return true;
        }
        if let Some(idx) = rest.find(MARK_SEEK) {
            let Some(sec) = parse_num_after_comma(&rest[idx + MARK_SEEK.len()..]).filter(|v| *v >= 0.0) else { return false };
            let target_ms = sec * 1000.0;
            self.anchor = Some((t, target_ms));
            self.just_started = false;
            self.just_sought = Some((t, target_ms));
            self.ended = false;
            return true;
        }
        if rest.contains(MARK_LEAVE_BUF) {
            if let Some((st, target_ms)) = self.just_sought.take() {
                if (0..5000).contains(&(t - st)) {
                    self.anchor = Some((t, target_ms));
                    return true;
                }
            }
            return false;
        }
        if rest.contains(MARK_END) {
            if rest.contains("\"reason\":\"call\"") || rest.contains("\"reason\":\"addToList\"") {
                return false;
            }
            let dur = self.track.as_ref().map(|x| x.dur_ms as f64).unwrap_or(0.0);
            self.anchor = Some((t, dur));
            self.pausing = true;
            self.ended = true;
            self.just_started = false;
            self.just_sought = None;
            return true;
        }
        if rest.contains(MARK_EXIT_APP) {
            self.reset();
            return true;
        }
        if let Some(ex) = parse_proc_exit(rest) {
            if self.app_pid != 0 && ex == self.app_pid {
                self.reset();
                return true;
            }
        }
        false
    }

    fn state(&self) -> Option<ElogState> {
        let tr = self.track.as_ref().filter(|t| t.song_id != 0 || !t.title.is_empty())?;
        let pos_ms = self.position_at(uptime_ms());
        Some(ElogState {
            song_id: tr.song_id,
            title: tr.title.clone(),
            artist: tr.artist.clone(),
            dur_sec: tr.dur_ms as f64 / 1000.0,
            pos_sec: pos_ms / 1000.0,
            playing: !self.pausing && !self.ended,
            live: self.live,
        })
    }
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
fn parse_yrc(s: &str) -> Vec<(f64, String)> {
    let mut v = vec![];
    for l in s.lines() {
        let l = l.trim();
        let Some((head, body)) = l.strip_prefix('[').and_then(|x| x.split_once(']')) else { continue };
        let Some((start_s, _)) = head.split_once(',') else { continue };
        let Ok(start_ms) = start_s.parse::<f64>() else { continue };
        let mut text = String::new();
        let mut rest = body;
        while let Some(open) = rest.find('(') {
            let after = &rest[open + 1..];
            let Some(close) = after.find(')') else { break };
            rest = &after[close + 1..];
            let next = rest.find('(').unwrap_or(rest.len());
            text.push_str(&rest[..next]);
            rest = &rest[next..];
        }
        let text = text.trim();
        if !text.is_empty() { v.push((start_ms / 1000.0, text.to_string())); }
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v
}
fn parse_lrc_or_yrc(s: &str) -> Vec<(f64, String)> {
    let v = parse_lrc(s);
    if v.len() > 2 { v } else { parse_yrc(s) }
}
fn netease_lyric(s: &str) -> Option<String> {
    let j = JsonObject::Parse(&HSTRING::from(s)).ok()?;
    if let Some(y) = j.GetNamedObject(&HSTRING::from("yrc")).ok().and_then(|o| o.GetNamedString(&HSTRING::from("lyric")).ok()).map(|s| s.to_string()) {
        if parse_yrc(&y).len() > 2 { return Some(y); }
    }
    if let Some(l) = j.GetNamedObject(&HSTRING::from("lrc")).ok().and_then(|o| o.GetNamedString(&HSTRING::from("lyric")).ok()).map(|s| s.to_string()) {
        if parse_lrc(&l).len() > 2 { return Some(l); }
    }
    None
}
/// 按网易云精确 songId 拉取官方歌词（优先 yrc 逐字歌词，兜底 lrc）
fn from_netease_id(id: u64) -> Option<String> {
    netease_lyric(&curl(&format!("https://music.163.com/api/song/lyric?id={id}&lv=1&tv=-1&yv=-1"), "https://music.163.com/")?)
}
/// 网易云音乐公开歌词
fn from_netease(artist: &str, title: &str, dur: f64) -> Option<(String, f64)> {
    let s = curl(&format!("https://music.163.com/api/search/get/web?s={}&type=1&limit=8", enc(&format!("{title} {artist}"))), "https://music.163.com/")?;
    let (id, sec) = best_netease(&s, artist, title, dur)?;
    let l = from_netease_id(id)?;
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

fn lyrics(artist: &str, title: &str, dur: f64, app: &str, song_id: u64) -> (Vec<(f64, String)>, f64) {
    if song_id > 0 {
        let f = dir().join(format!("ncm_{song_id}.lrc"));
        if let Ok(s) = std::fs::read_to_string(&f) {
            let v = parse_lrc_or_yrc(&s);
            let d = if dur <= 0.0 { v.last().map(|x| x.0 + 5.0).unwrap_or(0.0) } else { 0.0 };
            return (v, d);
        }
        if ONLINE.load(Relaxed) {
            if let Some(l) = from_netease_id(song_id) {
                let _ = std::fs::create_dir_all(dir());
                let _ = std::fs::write(f, &l);
                return (parse_lrc_or_yrc(&l), 0.0);
            }
        }
    }
    let name: String = format!("{artist} - {title}").chars().map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '_' } else { c }).take(120).collect();
    let f = dir().join(format!("{name}.lrc"));
    if let Ok(s) = std::fs::read_to_string(&f) {
        let v = parse_lrc_or_yrc(&s);
        let d = if dur <= 0.0 { v.last().map(|x| x.0 + 5.0).unwrap_or(0.0) } else { 0.0 };
        return (v, d);
    }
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
    (parse_lrc_or_yrc(&l), found_dur)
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
    #[test]
    fn yrc_fallback() {
        let v = parse_yrc("[12340,2500](12340,300,0)你(12640,400,0)好\n[15000,1000](15000,500,0)世界");
        assert_eq!(v, vec![(12.34, "你好".to_string()), (15.0, "世界".to_string())]);
    }
    #[test]
    fn lyric_timing_and_offset() {
        let smtc = Now { exact: false, ..Default::default() };
        let elog = Now { exact: true, ..Default::default() };
        assert!((smtc.lyric_pos_with(10.0, 0) - 10.15).abs() < 1e-6);
        assert!((elog.lyric_pos_with(10.0, 0) - 9.92).abs() < 1e-6);
        assert!((elog.lyric_pos_with(10.0, -250) - 9.67).abs() < 1e-6);
        assert!((elog.lyric_pos_with(10.0, 150) - 10.07).abs() < 1e-6);
        let both = r#"{"yrc":{"lyric":"[1000,1000](1000,500,0)一\n[2000,1000](2000,500,0)二\n[3000,1000](3000,500,0)三"},"lrc":{"lyric":"[00:01.00] 错\n[00:02.00] 错\n[00:03.00] 错"}}"#;
        let y = netease_lyric(both).unwrap();
        assert!(y.starts_with("[1000,1000]"));
        let lrc_only = r#"{"yrc":{"lyric":""},"lrc":{"lyric":"[00:01.00] 一\n[00:02.00] 二\n[00:03.00] 三"}}"#;
        let l = netease_lyric(lrc_only).unwrap();
        assert!(l.starts_with("[00:01.00]"));
    }
    #[test]
    fn elog_decode_and_replay() {
        let mut seen = [false; 256];
        for &x in &ELOG_DEC { seen[x as usize] = true; }
        assert!(seen.iter().all(|&b| b));
        assert_eq!(ELOG_DEC[ELOG_NL as usize], b'\n');

        let mut enc = [0u8; 256];
        for b in 0..256 { enc[ELOG_DEC[b] as usize] = b as u8; }
        let encode = |s: &str| s.bytes().map(|b| enc[b as usize]).collect::<Vec<_>>();

        let mut r = ElogReader {
            path: None, offset: 0, carry: vec![], track: None, anchor: None,
            pausing: true, ended: false, pending_meta: None, app_pid: 0, last_track_start_at: 0,
            just_started: false, just_sought: None, live: false, pending_smtc: None,
        };
        let l1 = r#"[13704:100:1226/013000:10000:INFO:play.cc(1)] "playOneTrackInPlayingList",{"id":"3423059546","name":"年少成名","artists":[{"name":"JinJiBeWater_隼"}],"duration":162279}"#;
        let l2 = r#"[13704:100:1226/013002:12000:INFO:play.cc(2)] native播放资源load完成，开始播放 {"songId":"3423059546","songDuration":"162279"}"#;
        let l2b = r#"[13704:100:1226/013002:12050:INFO:play.cc(4)] "native播放state",1"#;
        let l3 = r#"[13704:100:1226/013010:20000:INFO:play.cc(3)] "setPlayingPosition",45.5"#;
        let l3b = r#"[13704:100:1226/013010:20050:INFO:audio_player.cpp(518)] Leave buffering!"#;
        let l4 = r#"[13704:100:1226/013012:22000:INFO:play.cc(4)] "native播放state",2"#;
        let l5 = r#"[13704:100:1226/013020:30000:INFO:play.cc(5)] "native播放state",1"#;
        let l6 = r#"[13704:100:1226/013025:35000:INFO:play.cc(6)] "onPlayEnd handle reason",0"#;

        let mut raw = encode(&format!("{l1}\n"));
        ElogReader::decode_in_place(&mut raw);
        assert_eq!(String::from_utf8(raw).unwrap().trim_end(), l1);

        assert!(r.apply_line(l1, 10000, 10000));
        let tr = r.track.as_ref().unwrap();
        assert_eq!((tr.song_id, tr.title.as_str(), tr.artist.as_str(), tr.dur_ms), (3423059546, "年少成名", "JinJiBeWater_隼", 162279));
        assert!(r.apply_line(l2, 12000, 12000));
        assert!(r.apply_line(l2b, 12050, 12050));
        assert_eq!(r.position_at(14550), 2500.0);
        assert!(r.apply_line(l3, 20000, 20000));
        assert!(r.apply_line(l3b, 20050, 20050));
        assert_eq!(r.position_at(21050), 46500.0);
        assert!(r.apply_line(l4, 22000, 22000));
        assert!(r.pausing);
        assert_eq!(r.position_at(29000), 47450.0);
        assert!(r.apply_line(l5, 30000, 30000));
        assert!(!r.pausing);
        assert_eq!(r.position_at(31000), 48450.0);
        assert!(r.apply_line(l6, 35000, 35000));
        assert!(r.ended && r.pausing);
        assert_eq!(r.position_at(40000), 162279.0);
        let l7 = r#"[13704:100:1226/013030:40000:INFO:play.cc(2)] native播放资源load完成，开始播放 {"songId":"3423059546","songDuration":"162279"}"#;
        assert!(r.apply_line(l7, 40000, 40000));
        assert!(!r.ended && !r.pausing);
        assert_eq!(r.position_at(41500), 1500.0);

        // 切歌时旧歌 onPlayEnd(reason:call / addToList) 不应误冲新歌状态
        let l8 = r#"[13704:100:1226/013035:45000:INFO:play.cc(1)] "playOneTrackInPlayingList",{"id":"191174","name":"闭目入神","artists":[{"name":"郑中基"}],"duration":216360}"#;
        let l8_end = r#"[13704:100:1226/013035:45080:INFO:play.cc(6)] "onPlayEnd handle reason",{"reason":"call","code":-1,"playedTime":0}"#;
        assert!(r.apply_line(l8, 45000, 45000));
        assert!(!r.apply_line(l8_end, 45080, 45080));
        assert!(!r.ended && !r.pausing);
        assert_eq!(r.track.as_ref().unwrap().song_id, 191174);
        assert_eq!(r.track.as_ref().unwrap().title, "闭目入神");

        // 无 playOneTrackInPlayingList 时，由 SMTC 日志行 + MARK_STARTED 补齐歌名和歌手
        let l9_smtc = r#"[13704:28216:1226/013040:50000:INFO:smtc_wrapper.cpp(155)] [SMTCWrapper] SMTC title=于是, artist=郑润泽"#;
        let l9_end = r#"[13704:100:1226/013040:50020:INFO:play.cc(6)] "onPlayEnd handle reason",{"reason":"addToList","code":-1,"playedTime":0}"#;
        let l9_start = r#"[13704:100:1226/013040:50050:INFO:play.cc(2)] native播放资源load完成，开始播放 {"songId":"1303464858","songDuration":"231000"}"#;
        assert!(!r.apply_line(l9_smtc, 50000, 50000));
        assert!(!r.apply_line(l9_end, 50020, 50020));
        assert!(r.apply_line(l9_start, 50050, 50050));
        let tr = r.track.as_ref().unwrap();
        assert_eq!((tr.song_id, tr.title.as_str(), tr.artist.as_str(), tr.dur_ms), (1303464858, "于是", "郑润泽", 231000));
        assert!(!r.ended && !r.pausing);
    }
}
