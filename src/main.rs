#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! vidsite —— 选一个文件夹，生成一个像视频网站一样的本地浏览页。
//!
//! 程序本身只做两件事：扫描文件夹、把视频文件通过 HTTP 交给浏览器。
//! 缩略图和时长由浏览器解码后回传缓存，因此不依赖 ffmpeg 等任何外部工具，
//! 编译出来就是一个可以随手拷给别人的独立 exe。
//!
//! 作者：Alicetanker
//! 声明：本项目全部代码由 AI（WorkBuddy）生成。

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const HTML: &str = include_str!("index.html");

const EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "ts", "mts", "m2ts",
    "rmvb", "rm", "3gp", "vob", "asf", "ogv", "divx", "f4v",
];

const SKIP_DIRS: &[&str] = &["$recycle.bin", "system volume information", "node_modules", ".git"];

/// 抽帧策略版本：改了取帧方式就 +1，旧缓存自动作废。
const THUMB_VER: u32 = 2;

// ---------- 数据 ----------

#[derive(Clone, Serialize)]
struct Video {
    id: String,
    #[serde(skip)]
    path: PathBuf,
    name: String,
    dir: String,
    size: u64,
    mtime: u64,
    ext: String,
    dur: f64,
    w: u32,
    h: u32,
    thumb: bool,
    fail: bool,
}

#[derive(Clone, Copy, Default)]
struct Meta {
    dur: f64,
    w: u32,
    h: u32,
}

/// 每个文件夹的统计。
/// items = 该文件夹**本层直接**看得见的元素个数（文件 + 子文件夹，子文件夹只算 1 个）；
/// size / videos = 含子文件夹的累计值，"按大小排序"和 Windows 资源管理器里看到的文件夹属性一致。
#[derive(Clone, Default, Serialize, Deserialize)]
struct DirStat {
    #[serde(default)]
    path: String,
    #[serde(default)]
    items: u64,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    videos: u64,
}

/// 一次扫描的结果：视频清单 + 各文件夹统计。
#[derive(Default)]
struct Snap {
    items: Vec<Video>,
    dirs: Vec<DirStat>,
}

struct State {
    root: Mutex<Option<PathBuf>>,
    items: Mutex<Arc<Snap>>,
    scan_at: Mutex<Instant>,
    meta: Mutex<HashMap<String, Meta>>,
    thumbs: Mutex<HashSet<String>>,
    fails: Mutex<HashSet<String>>,
    /// 缓存根目录（软件目录下的"缓存"文件夹）
    base: PathBuf,
    /// 当前主文件夹对应的那一份缓存目录
    cur: Mutex<PathBuf>,
    /// 上次写入 index.json 时的内容指纹，避免重复落盘
    sig: Mutex<u64>,
    /// 当前开着的页面：页面 id → 最后一次心跳时间。全部页面关掉就退出程序。
    clients: Mutex<HashMap<String, Instant>>,
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 把文件夹名变成能安全当目录名的样子。
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_control() || "<>:\"/\\|?*".contains(c) {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    let t: String = out.trim().trim_matches('.').chars().take(40).collect();
    if t.is_empty() {
        "根目录".into()
    } else {
        t
    }
}

/// 每份缓存目录里的 info.json：说明这份缓存对应哪个视频文件夹。
#[derive(Serialize, Deserialize)]
struct Info {
    root: String,
    title: String,
    videos: usize,
    created: u64,
    last: u64,
}

/// index.json 里的每一条：索引快照（文件夹读不到时用它兜底）。
#[derive(Serialize, Deserialize)]
struct IndexItem {
    id: String,
    path: String,
    name: String,
    dir: String,
    size: u64,
    mtime: u64,
    ext: String,
    dur: f64,
    w: u32,
    h: u32,
}

/// 缓存管理面板里的一行。
#[derive(Serialize)]
struct CacheOut {
    id: String,
    root: String,
    title: String,
    videos: usize,
    thumbs: usize,
    size: u64,
    last: u64,
    exists: bool,
    current: bool,
}

fn scan(root: &Path) -> Snap {
    let mut items = Vec::new();
    let mut dirs = Vec::new();
    walk(root, "", &mut items, &mut dirs, 0);
    items.sort_by(|a, b| {
        a.dir
            .cmp(&b.dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    dirs.sort_by(|a, b| a.path.cmp(&b.path));
    Snap { items, dirs }
}

/// 遍历目录树，顺带统计每个文件夹的元素数、大小与视频数。
/// `rel` 是当前目录相对主文件夹的路径（用 `/` 分隔，根目录为空串）。
fn walk(
    dir: &Path,
    rel: &str,
    out: &mut Vec<Video>,
    dirs: &mut Vec<DirStat>,
    depth: usize,
) {
    if depth > 24 {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    // 本层直接看得见的元素：文件 + 子文件夹（子文件夹只算 1 个）
    let mut own_items = 0u64;
    // 本层直属文件的大小与视频数
    let (mut own_size, mut own_videos) = (0u64, 0u64);
    // 含子文件夹的累计值
    let (mut all_size, mut all_videos) = (0u64, 0u64);
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let ft = match e.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let path = e.path();
        if ft.is_dir() {
            if !SKIP_DIRS.contains(&name.to_lowercase().as_str()) {
                own_items += 1;
                let child_rel = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{}/{}", rel, name)
                };
                let before = dirs.len();
                walk(&path, &child_rel, out, dirs, depth + 1);
                // 子文件夹把自己的统计放在最后一条，把它汇总进来。
                // 没新增条目说明这个子目录读不了（权限/超深），不能把上一条的数再算一遍。
                if dirs.len() > before {
                    if let Some(child) = dirs.last() {
                        all_size += child.size;
                        all_videos += child.videos;
                    }
                }
            }
        } else if ft.is_file() {
            let md = match e.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            own_items += 1;
            own_size += md.len();
            let ext = match path.extension() {
                Some(x) => x.to_string_lossy().to_lowercase(),
                None => continue,
            };
            if !EXTS.contains(&ext.as_str()) {
                continue;
            }
            own_videos += 1;
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(Video {
                id: format!("{:016x}", fnv1a(&path.to_string_lossy())),
                path,
                name,
                dir: rel.to_string(),
                size: md.len(),
                mtime,
                ext,
                dur: 0.0,
                w: 0,
                h: 0,
                thumb: false,
                fail: false,
            });
        }
    }
    all_size += own_size;
    all_videos += own_videos;
    dirs.push(DirStat {
        path: rel.to_string(),
        items: own_items,
        size: all_size,
        videos: all_videos,
    });
}

impl State {
    /// 缓存键带上大小和修改时间：视频文件一改，旧缩略图自动失效。
    /// THUMB_VER 是抽帧策略的版本号：策略一改，旧缩略图全部作废重做。
    fn key(&self, v: &Video) -> String {
        format!("{}_{}_{}_v{}", v.id, v.size, v.mtime, THUMB_VER)
    }

    fn cur_dir(&self) -> PathBuf {
        self.cur.lock().unwrap().clone()
    }

    fn thumb_path(&self, key: &str) -> PathBuf {
        self.cur_dir().join("thumbs").join(format!("{}.jpg", key))
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.cur_dir().join("meta").join(format!("{}.txt", key))
    }

    fn fail_path(&self, key: &str) -> PathBuf {
        self.cur_dir().join("fails").join(key)
    }

    /// 每个主文件夹独占一份缓存：目录名 = 文件夹名 + 路径指纹，
    /// 同名但不同路径的两个文件夹不会互相覆盖。
    fn dir_for(&self, root: &Path) -> PathBuf {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let h = fnv1a(&root.to_string_lossy());
        self.base
            .join(format!("{}_{:08x}", slug(&name), (h & 0xffff_ffff) as u32))
    }

    fn load_entry(&self, dir: &Path) {
        let mut thumbs = self.thumbs.lock().unwrap();
        if let Ok(rd) = fs::read_dir(dir.join("thumbs")) {
            for e in rd.flatten() {
                if let Some(k) = e.path().file_stem() {
                    thumbs.insert(k.to_string_lossy().to_string());
                }
            }
        }
        drop(thumbs);
        let mut fails = self.fails.lock().unwrap();
        if let Ok(rd) = fs::read_dir(dir.join("fails")) {
            for e in rd.flatten() {
                if let Some(k) = e.path().file_stem() {
                    fails.insert(k.to_string_lossy().to_string());
                }
            }
        }
        drop(fails);
        let mut meta = self.meta.lock().unwrap();
        if let Ok(rd) = fs::read_dir(dir.join("meta")) {
            for e in rd.flatten() {
                let p = e.path();
                let key = match p.file_stem() {
                    Some(k) => k.to_string_lossy().to_string(),
                    None => continue,
                };
                if let Ok(s) = fs::read_to_string(&p) {
                    let mut it = s.lines();
                    meta.insert(
                        key,
                        Meta {
                            dur: it.next().and_then(|x| x.parse().ok()).unwrap_or(0.0),
                            w: it.next().and_then(|x| x.parse().ok()).unwrap_or(0),
                            h: it.next().and_then(|x| x.parse().ok()).unwrap_or(0),
                        },
                    );
                }
            }
        }
    }

    fn set_root(&self, p: PathBuf) {
        let dir = self.dir_for(&p);
        let _ = ensure_entry(&dir);
        let title = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "视频导览".into());
        let created = fs::read_to_string(dir.join("info.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Info>(&s).ok())
            .map(|i| i.created)
            .unwrap_or_else(now_secs);
        let info = Info {
            root: p.to_string_lossy().to_string(),
            title,
            videos: 0,
            created,
            last: now_secs(),
        };
        if let Ok(s) = serde_json::to_string(&info) {
            let _ = fs::write(dir.join("info.json"), s);
        }

        // 换主文件夹 = 换一整套缓存：先清空内存里的，再从新的那份目录里读出来
        *self.cur.lock().unwrap() = dir.clone();
        self.meta.lock().unwrap().clear();
        self.thumbs.lock().unwrap().clear();
        self.fails.lock().unwrap().clear();
        self.load_entry(&dir);
        *self.sig.lock().unwrap() = 0;

        *self.root.lock().unwrap() = Some(p);
        *self.items.lock().unwrap() = Arc::new(Snap::default());
        *self.scan_at.lock().unwrap() = Instant::now() - Duration::from_secs(60);
    }

    /// 当前目录的扫描结果；距上次扫描超过 3 秒就重新扫一遍，
    /// 所以往文件夹里新放视频，刷新页面就能看到。
    fn snapshot(&self) -> Arc<Snap> {
        let root = match self.root.lock().unwrap().clone() {
            Some(r) => r,
            None => return Arc::new(Snap::default()),
        };
        let mut at = self.scan_at.lock().unwrap();
        if at.elapsed() < Duration::from_secs(3) {
            return self.items.lock().unwrap().clone();
        }
        let dir = self.cur_dir();
        let fresh = if fs::read_dir(&root).is_ok() {
            let s = scan(&root);
            self.save_index(&dir, &s);
            Arc::new(s)
        } else {
            // 文件夹暂时读不到（比如移动硬盘拔了）：退回上次落盘的索引
            Arc::new(self.load_index(&dir))
        };
        *self.items.lock().unwrap() = fresh.clone();
        *at = Instant::now();
        fresh
    }

    /// 索引快照：内容有变化才重写，顺带刷新 info.json 里的数量和最后使用时间。
    fn save_index(&self, dir: &Path, snap: &Snap) {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for v in &snap.items {
            for b in format!("{}|{}|{};", v.id, v.size, v.mtime).bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        for d in &snap.dirs {
            for b in format!("{}|{}|{};", d.path, d.items, d.size).bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        {
            let mut sig = self.sig.lock().unwrap();
            if *sig == h {
                return;
            }
            *sig = h;
        }
        let list: Vec<IndexItem> = {
            let meta = self.meta.lock().unwrap();
            snap.items
                .iter()
                .map(|v| {
                    let m = meta.get(&self.key(v)).copied().unwrap_or_default();
                    IndexItem {
                        id: v.id.clone(),
                        path: v.path.to_string_lossy().to_string(),
                        name: v.name.clone(),
                        dir: v.dir.clone(),
                        size: v.size,
                        mtime: v.mtime,
                        ext: v.ext.clone(),
                        dur: m.dur,
                        w: m.w,
                        h: m.h,
                    }
                })
                .collect()
        };
        if let Ok(s) = serde_json::to_string(&list) {
            let tmp = dir.join("index.json.tmp");
            if fs::write(&tmp, s).is_ok() {
                let _ = fs::rename(&tmp, dir.join("index.json"));
            }
        }
        if let Ok(s) = serde_json::to_string(&snap.dirs) {
            let tmp = dir.join("dirs.json.tmp");
            if fs::write(&tmp, s).is_ok() {
                let _ = fs::rename(&tmp, dir.join("dirs.json"));
            }
        }
        if let Ok(s) = fs::read_to_string(dir.join("info.json")) {
            if let Ok(mut info) = serde_json::from_str::<Info>(&s) {
                info.videos = list.len();
                info.last = now_secs();
                if let Ok(out) = serde_json::to_string(&info) {
                    let _ = fs::write(dir.join("info.json"), out);
                }
            }
        }
    }

    fn load_index(&self, dir: &Path) -> Snap {
        let items = match fs::read_to_string(dir.join("index.json")) {
            Ok(s) => serde_json::from_str::<Vec<IndexItem>>(&s)
                .unwrap_or_default()
                .into_iter()
                .map(|i| Video {
                    id: i.id,
                    path: PathBuf::from(i.path),
                    name: i.name,
                    dir: i.dir,
                    size: i.size,
                    mtime: i.mtime,
                    ext: i.ext,
                    dur: i.dur,
                    w: i.w,
                    h: i.h,
                    thumb: false,
                    fail: false,
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        let dirs = fs::read_to_string(dir.join("dirs.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<DirStat>>(&s).ok())
            .unwrap_or_default();
        Snap { items, dirs }
    }

    fn find(&self, id: &str) -> Option<Video> {
        self.snapshot().items.iter().find(|v| v.id == id).cloned()
    }
}

// ---------- HTTP ----------

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn text(body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body).with_header(hdr("Content-Type", "text/plain; charset=utf-8"))
}

fn json(body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_header(hdr("Content-Type", "application/json; charset=utf-8"))
        .with_header(hdr("Cache-Control", "no-store"))
}

fn not_found(req: Request) {
    let _ = req.respond(text("404").with_status_code(404));
}

fn mime(ext: &str) -> &'static str {
    match ext {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "ts" | "mts" | "m2ts" => "video/mp2t",
        "avi" => "video/x-msvideo",
        "wmv" | "asf" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "mpg" | "mpeg" | "vob" => "video/mpeg",
        "ogv" => "video/ogg",
        "3gp" => "video/3gpp",
        _ => "application/octet-stream",
    }
}

fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let s = h.strip_prefix("bytes=")?;
    let (a, b) = s.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if len == 0 {
        return None;
    }
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        let n = n.min(len);
        Some((len - n, len - 1))
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() { len - 1 } else { b.parse::<u64>().ok()?.min(len - 1) };
        (start <= end && start < len).then_some((start, end))
    }
}

/// 带 Range 的视频流：浏览器播放和拖进度条都靠它。
fn serve_video(req: Request, v: &Video) {
    let mut file = match File::open(&v.path) {
        Ok(f) => f,
        Err(_) => return not_found(req),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let range = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_string());

    let (start, end, code) = match range.as_deref().map(|r| parse_range(r, len)) {
        Some(Some((s, e))) => (s, e, 206),
        Some(None) => {
            let r = Response::from_data(Vec::new())
                .with_status_code(416)
                .with_header(hdr("Content-Range", &format!("bytes */{}", len)));
            let _ = req.respond(r);
            return;
        }
        None => (0, len.saturating_sub(1), 200),
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return not_found(req);
    }
    let n = end - start + 1;
    let mut headers = vec![hdr("Content-Type", mime(&v.ext)), hdr("Accept-Ranges", "bytes")];
    if code == 206 {
        headers.push(hdr("Content-Range", &format!("bytes {}-{}/{}", start, end, len)));
    }
    let resp = Response::new(StatusCode(code), headers, file.take(n), Some(n as usize), None);
    let _ = req.respond(resp);
}

fn query_param(q: &str, name: &str) -> Option<String> {
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn read_body(req: &mut Request, limit: u64) -> Vec<u8> {
    let mut b = Vec::new();
    let _ = req.as_reader().take(limit).read_to_end(&mut b);
    b
}

#[derive(Serialize)]
struct StateOut {
    root: Option<String>,
    last: Option<String>,
    base: String,
}

#[derive(Serialize)]
struct DirItem {
    name: String,
    path: String,
    videos: usize,
}

#[derive(Serialize)]
struct DirOut {
    path: String,
    parent: Option<String>,
    dirs: Vec<DirItem>,
}

/// Windows 的 canonicalize 会带上 \\?\ 前缀，展示和保存时去掉它。
fn clean_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().to_string();
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p,
    }
}

fn hexval(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 某个文件夹里直接放了多少个视频（不递归），用于选目录时提示。
fn count_videos(dir: &Path) -> usize {
    match fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .filter(|e| {
                let p = e.path();
                p.is_file()
                    && p.extension()
                        .map(|x| EXTS.contains(&x.to_string_lossy().to_lowercase().as_str()))
                        .unwrap_or(false)
            })
            .count(),
        Err(_) => 0,
    }
}

/// 供启动页"浏览文件夹"使用：列出某个目录下的子文件夹。
fn list_dirs(path: &str) -> Result<DirOut, String> {
    let mut dirs = Vec::new();
    let (cur, parent) = if path.is_empty() {
        // 不给路径时：Windows 列出所有盘符，其他系统从根目录开始
        if cfg!(windows) {
            for c in b'A'..=b'Z' {
                let p = PathBuf::from(format!("{}:\\", c as char));
                if p.is_dir() {
                    dirs.push(DirItem {
                        name: format!("{} 盘", c as char),
                        path: p.to_string_lossy().to_string(),
                        videos: count_videos(&p),
                    });
                }
            }
            (String::new(), None)
        } else {
            ("/".to_string(), None)
        }
    } else {
        let p = PathBuf::from(path);
        if !p.is_dir() {
            return Err("这个路径不是文件夹".into());
        }
        let rd = fs::read_dir(&p).map_err(|e| format!("无法读取：{}", e))?;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || SKIP_DIRS.contains(&name.to_lowercase().as_str()) {
                continue;
            }
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let sub = e.path();
            dirs.push(DirItem {
                name,
                videos: count_videos(&sub),
                path: sub.to_string_lossy().to_string(),
            });
        }
        let parent = p.parent().map(|x| x.to_string_lossy().to_string());
        (p.to_string_lossy().to_string(), parent)
    };
    dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(DirOut { path: cur, parent, dirs })
}

fn ensure_entry(dir: &Path) -> std::io::Result<()> {
    for sub in ["", "thumbs", "meta", "fails"] {
        fs::create_dir_all(dir.join(sub))?;
    }
    Ok(())
}

fn dir_size(dir: &Path, thumbs: &mut usize) -> u64 {
    let mut total = 0u64;
    for sub in ["thumbs", "meta", "fails"] {
        if let Ok(rd) = fs::read_dir(dir.join(sub)) {
            for f in rd.flatten() {
                if let Ok(m) = f.metadata() {
                    if m.is_file() {
                        total += m.len();
                        if sub == "thumbs" {
                            *thumbs += 1;
                        }
                    }
                }
            }
        }
    }
    if let Ok(m) = fs::metadata(dir.join("index.json")) {
        total += m.len();
    }
    total
}

/// 列出缓存根目录下的每一份缓存（最近使用的排前面）。
fn list_caches(st: &State) -> Vec<CacheOut> {
    let cur = st.cur_dir();
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(&st.base) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let id = e.file_name().to_string_lossy().to_string();
            if id.starts_with('.') {
                continue;
            }
            let info = fs::read_to_string(p.join("info.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Info>(&s).ok());
            let (root, title, videos, last) = match info {
                Some(i) => (i.root, i.title, i.videos, i.last),
                None => (String::new(), id.clone(), 0, 0),
            };
            let mut thumbs = 0usize;
            let size = dir_size(&p, &mut thumbs);
            out.push(CacheOut {
                id,
                exists: !root.is_empty() && Path::new(&root).is_dir(),
                root,
                title,
                videos,
                thumbs,
                size,
                last,
                current: p == cur,
            });
        }
    }
    out.sort_by(|a, b| b.last.cmp(&a.last));
    out
}

/// 删掉一份缓存。只允许删缓存根目录下的直接子目录，防止越界。
fn delete_cache(st: &State, name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("无效的缓存名称".into());
    }
    let dir = st.base.join(name);
    if !dir.is_dir() {
        return Err("这份缓存已经不存在了".into());
    }
    fs::remove_dir_all(&dir).map_err(|_| "删除失败，可能有文件正在被占用".to_string())?;
    if dir == st.cur_dir() {
        // 正在看的这一份：清空内存里的记录，目录重建为空，缩略图会重新生成
        st.meta.lock().unwrap().clear();
        st.thumbs.lock().unwrap().clear();
        st.fails.lock().unwrap().clear();
        *st.sig.lock().unwrap() = 0;
        let _ = ensure_entry(&dir);
        if let Some(root) = st.root.lock().unwrap().clone() {
            let title = root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "视频导览".into());
            let info = Info {
                root: root.to_string_lossy().to_string(),
                title,
                videos: 0,
                created: now_secs(),
                last: now_secs(),
            };
            if let Ok(s) = serde_json::to_string(&info) {
                let _ = fs::write(dir.join("info.json"), s);
            }
        }
    }
    Ok(())
}

fn open_folder(p: &Path) {
    let r = if cfg!(windows) {
        Command::new("explorer").arg(p).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(p).spawn()
    } else {
        Command::new("xdg-open").arg(p).spawn()
    };
    let _ = r;
}

#[derive(Serialize)]
struct ListOut {
    root: String,
    title: String,
    total: usize,
    cached: usize,
    items: Vec<Video>,
    dirs: Vec<DirStat>,
}

fn handle(st: &Arc<State>, mut req: Request) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let post = req.method() == &Method::Post;

    match path {
        "/" | "/index.html" => {
            let r = Response::from_string(HTML).with_header(hdr("Content-Type", "text/html; charset=utf-8"));
            let _ = req.respond(r);
        }
        "/favicon.ico" => {
            let _ = req.respond(Response::from_data(Vec::new()).with_status_code(204));
        }
        "/api/ping" => {
            // 第二行带缓存根目录：别的安装据此判断"是不是自己人"
            let body = format!("vidsite\n{}", st.base.to_string_lossy());
            let _ = req.respond(text(&body));
        }
        "/api/state" => {
            let root = st.root.lock().unwrap().as_ref().map(|p| p.to_string_lossy().to_string());
            let last = fs::read_to_string(st.base.join("last.txt")).ok().map(|s| s.trim().to_string());
            let base = st.base.to_string_lossy().to_string();
            let body =
                serde_json::to_string(&StateOut { root, last, base }).unwrap_or_else(|_| "{}".into());
            let _ = req.respond(json(body));
        }
        "/api/ls" => {
            let want = query_param(query, "path").map(|s| percent_decode(&s)).unwrap_or_default();
            let body = match list_dirs(&want) {
                Ok(d) => serde_json::to_string(&d).unwrap_or_else(|_| "{}".into()),
                Err(e) => serde_json::json!({ "error": e }).to_string(),
            };
            let _ = req.respond(json(body));
        }
        "/api/open" if post => {
            let raw = String::from_utf8_lossy(&read_body(&mut req, 64 * 1024)).trim().to_string();
            let raw = raw.trim_matches('"').to_string();
            let result = fs::canonicalize(&raw)
                .map(clean_path)
                .map_err(|e| format!("无法打开这个路径：{}", e))
                .and_then(|p| if p.is_dir() { Ok(p) } else { Err("这不是一个文件夹".to_string()) });
            let body = match result {
                Ok(p) => {
                    let _ = fs::write(st.base.join("last.txt"), p.to_string_lossy().as_bytes());
                    st.set_root(p);
                    "{\"ok\":true}".to_string()
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e }).to_string(),
            };
            let _ = req.respond(json(body));
        }
        "/api/caches" => {
            let body = serde_json::to_string(&list_caches(st)).unwrap_or_else(|_| "[]".into());
            let _ = req.respond(json(body));
        }
        "/api/cache/del" if post => {
            let name = String::from_utf8_lossy(&read_body(&mut req, 4096)).trim().to_string();
            let body = match delete_cache(st, &name) {
                Ok(_) => "{\"ok\":true}".to_string(),
                Err(e) => serde_json::json!({ "ok": false, "error": e }).to_string(),
            };
            let _ = req.respond(json(body));
        }
        "/api/cache/clear" if post => {
            let mut err = None;
            if let Ok(rd) = fs::read_dir(&st.base) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if let Err(e) = delete_cache(st, &name) {
                        err = Some(e);
                    }
                }
            }
            let body = match err {
                Some(e) => serde_json::json!({ "ok": false, "error": e }).to_string(),
                None => "{\"ok\":true}".to_string(),
            };
            let _ = req.respond(json(body));
        }
        "/api/cache/open" if post => {
            let name = String::from_utf8_lossy(&read_body(&mut req, 4096)).trim().to_string();
            let dir = if name.is_empty() { st.base.clone() } else { st.base.join(&name) };
            if name.contains('/') || name.contains('\\') || name.contains("..") {
                return not_found(req);
            }
            if dir.is_dir() {
                open_folder(&dir);
            }
            let _ = req.respond(text("ok"));
        }
        "/api/quit" if post => {
            let _ = req.respond(text("bye"));
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(300));
                std::process::exit(0);
            });
        }
        // 页面心跳：只要还有页面开着，程序就活着
        "/api/hb" if post => {
            if let Some(c) = query_param(query, "c") {
                if !c.is_empty() && c.len() <= 64 {
                    st.clients.lock().unwrap().insert(c, Instant::now());
                }
            }
            let _ = req.respond(text("ok"));
        }
        // 页面关闭时发来的告别：立刻注销，页面全关后程序退出
        "/api/bye" if post => {
            if let Some(c) = query_param(query, "c") {
                st.clients.lock().unwrap().remove(&c);
            }
            let _ = req.respond(text("ok"));
        }
        "/api/list" => {
            let snap = st.snapshot();
            let meta = st.meta.lock().unwrap();
            let thumbs = st.thumbs.lock().unwrap();
            let fails = st.fails.lock().unwrap();
            let mut cached = 0usize;
            let items: Vec<Video> = snap
                .items
                .iter()
                .map(|v| {
                    let mut v = v.clone();
                    let key = st.key(&v);
                    if let Some(m) = meta.get(&key) {
                        v.dur = m.dur;
                        v.w = m.w;
                        v.h = m.h;
                    }
                    if thumbs.contains(&key) {
                        v.thumb = true;
                        cached += 1;
                    }
                    v.fail = fails.contains(&key);
                    v
                })
                .collect();
            drop(meta);
            drop(thumbs);
            drop(fails);
            let root = st
                .root
                .lock()
                .unwrap()
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let title = st
                .root
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                .unwrap_or_else(|| "视频导览".into());
            let body = serde_json::to_string(&ListOut {
                root,
                title,
                total: items.len(),
                cached,
                items,
                dirs: snap.dirs.clone(),
            })
            .unwrap_or_else(|_| "{}".into());
            let _ = req.respond(json(body));
        }
        p if p.starts_with("/t/") => {
            let v = match st.find(&p[3..]) {
                Some(v) => v,
                None => return not_found(req),
            };
            let f = st.thumb_path(&st.key(&v));
            match fs::read(f) {
                Ok(buf) => {
                    let r = Response::from_data(buf)
                        .with_header(hdr("Content-Type", "image/jpeg"))
                        .with_header(hdr("Cache-Control", "public, max-age=86400"));
                    let _ = req.respond(r);
                }
                Err(_) => not_found(req),
            }
        }
        p if p.starts_with("/api/thumb/") && post => {
            let v = match st.find(&p[11..]) {
                Some(v) => v,
                None => return not_found(req),
            };
            let key = st.key(&v);
            // 浏览器解不了的视频：记下来，下次不再重试
            if query_param(query, "fail").is_some() {
                let _ = fs::write(st.fail_path(&key), b"1");
                st.fails.lock().unwrap().insert(key);
                let _ = req.respond(text("ok"));
                return;
            }
            let body = read_body(&mut req, 4 * 1024 * 1024);
            if body.len() < 100 {
                return not_found(req);
            }
            let out = st.thumb_path(&key);
            let tmp = out.with_extension("tmp");
            if fs::write(&tmp, &body).is_ok() {
                let _ = fs::rename(&tmp, &out);
                st.thumbs.lock().unwrap().insert(key.clone());
                let _ = fs::remove_file(st.fail_path(&key));
                st.fails.lock().unwrap().remove(&key);
            }
            let dur: f64 = query_param(query, "dur").and_then(|x| x.parse().ok()).unwrap_or(0.0);
            let w: u32 = query_param(query, "w").and_then(|x| x.parse().ok()).unwrap_or(0);
            let h: u32 = query_param(query, "h").and_then(|x| x.parse().ok()).unwrap_or(0);
            if dur > 0.0 || w > 0 {
                // 已经有更完整的信息时，不被空值覆盖
                let keep = st
                    .meta
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map(|m| m.dur > 0.0 && dur <= 0.0)
                    .unwrap_or(false);
                if !keep {
                    let _ = fs::write(st.meta_path(&key), format!("{}\n{}\n{}", dur, w, h));
                    st.meta.lock().unwrap().insert(key, Meta { dur, w, h });
                }
            }
            let _ = req.respond(text("ok"));
        }
        p if p.starts_with("/v/") => match st.find(&p[3..]) {
            Some(v) => serve_video(req, &v),
            None => not_found(req),
        },
        _ => not_found(req),
    }
}

// ---------- 启动 ----------

struct Args {
    root: Option<PathBuf>,
    port: u16,
    open: bool,
    cache: Option<PathBuf>,
    /// 关掉所有页面后也继续在后台运行（默认：页面全关就退出）
    keep: bool,
}

fn parse_args() -> Args {
    let mut a = Args { root: None, port: 8080, open: true, cache: None, keep: false };
    let mut it = env::args().skip(1);
    while let Some(s) = it.next() {
        match s.as_str() {
            "--port" => a.port = it.next().and_then(|x| x.parse().ok()).unwrap_or(8080),
            "--cache" => a.cache = it.next().map(PathBuf::from),
            "--no-open" => a.open = false,
            "--keep-alive" => a.keep = true,
            _ => a.root = Some(PathBuf::from(s)),
        }
    }
    a
}

/// 缓存默认放在软件自己的目录下：缓存跟着软件走，拷走或卸载都在一起。
fn default_cache() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("缓存");
        }
    }
    fallback_cache()
}

/// 软件目录写不了（比如被装进了 Program Files）时退到这里。
fn fallback_cache() -> PathBuf {
    if let Ok(d) = env::var("LOCALAPPDATA") {
        return PathBuf::from(d).join("视频导览").join("缓存");
    }
    if let Ok(d) = env::var("XDG_CACHE_HOME") {
        return PathBuf::from(d).join("vidsite");
    }
    if let Ok(h) = env::var("HOME") {
        return PathBuf::from(h).join(".cache").join("vidsite");
    }
    env::temp_dir().join("vidsite")
}

fn writable(d: &Path) -> bool {
    let p = d.join(".write-test");
    match fs::write(&p, b"1") {
        Ok(_) => {
            let _ = fs::remove_file(&p);
            true
        }
        Err(_) => false,
    }
}

fn open_browser(url: &str) {
    let r = if cfg!(windows) {
        Command::new("cmd").args(["/c", "start", "", url]).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    let _ = r;
}

/// 端口上是不是已经有一个 vidsite 在跑；是的话返回它的缓存根目录。
/// 旧版本只回 "vidsite" 没有路径，返回 None——宁可不复用，也不能把别人的缓存当成自己的。
fn vidsite_base(port: u16) -> Option<String> {
    let mut s = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(s) => s,
        Err(_) => return None,
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = s.write_all(b"GET /api/ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    let body = buf.split("\r\n\r\n").nth(1).unwrap_or("");
    let mut it = body.lines();
    if it.next().map(|x| x.trim()) != Some("vidsite") {
        return None;
    }
    let base = it.next().unwrap_or("").trim().to_string();
    if base.is_empty() {
        None
    } else {
        Some(base)
    }
}

/// 两个路径是不是同一个目录（忽略大小写，解析不了就按原样比）。
fn same_dir(a: &Path, b: &Path) -> bool {
    let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca.to_string_lossy().to_lowercase() == cb.to_string_lossy().to_lowercase()
}

fn die(msg: &str) -> ! {
    eprintln!("错误: {}", msg);
    std::process::exit(1);
}

fn ensure_dirs(p: &Path) -> std::io::Result<()> {
    fs::create_dir_all(p)
}

fn main() {
    let args = parse_args();
    // 缓存根目录：软件目录写不了就退到用户目录
    let mut base = args.cache.unwrap_or_else(default_cache);
    if ensure_dirs(&base).is_err() || !writable(&base) {
        base = fallback_cache();
        if let Err(e) = ensure_dirs(&base) {
            die(&format!("无法创建缓存目录 {}：{}", base.display(), e));
        }
    }

    let state = Arc::new(State {
        root: Mutex::new(None),
        items: Mutex::new(Arc::new(Snap::default())),
        scan_at: Mutex::new(Instant::now() - Duration::from_secs(60)),
        meta: Mutex::new(HashMap::new()),
        thumbs: Mutex::new(HashSet::new()),
        fails: Mutex::new(HashSet::new()),
        cur: Mutex::new(base.clone()),
        base,
        sig: Mutex::new(0),
        clients: Mutex::new(HashMap::new()),
    });
    if let Some(r) = &args.root {
        if let Ok(p) = fs::canonicalize(r).map(clean_path) {
            if p.is_dir() {
                state.set_root(p);
            }
        }
    }

    // 端口被占用就顺延；只有占用者是"同一份安装"（缓存目录相同）的另一个实例，
    // 才直接打开它的页面。别的安装各用各的缓存，互不干扰。
    let mut bound = None;
    for i in 0..20u16 {
        let port = args.port + i;
        if let Ok(s) = Server::http(format!("127.0.0.1:{}", port)) {
            bound = Some((s, port));
            break;
        }
        if let Some(b) = vidsite_base(port) {
            if same_dir(Path::new(&b), &state.base) {
                open_browser(&format!("http://127.0.0.1:{}/", port));
                return;
            }
        }
    }
    let (server, port) = bound.unwrap_or_else(|| die("连续 20 个端口都被占用了，请用 --port 指定一个端口"));
    let server = Arc::new(server);
    let url = format!("http://127.0.0.1:{}/", port);
    println!("视频导览已启动: {}", url);
    println!("由 Alicetanker 制作 · 关闭所有页面即自动退出（--keep-alive 可保持后台运行）");

    // 看门狗：页面全关就退出，端口不留着。
    // - 页面关闭时会发 /api/bye，立刻注销；
    // - 浏览器被强杀时收不到告别，靠心跳超时（后台标签页会被浏览器降频，留足 2 分钟）。
    if !args.keep {
        let st = state.clone();
        thread::spawn(move || {
            let mut ever = false;
            let mut empty_since: Option<Instant> = None;
            loop {
                thread::sleep(Duration::from_secs(2));
                let now = Instant::now();
                let mut c = st.clients.lock().unwrap();
                c.retain(|_, t| now.duration_since(*t) < Duration::from_secs(120));
                if !c.is_empty() {
                    ever = true;
                    empty_since = None;
                    continue;
                }
                if !ever {
                    continue; // 页面还没打开过，不许退
                }
                let since = *empty_since.get_or_insert(now);
                if now.duration_since(since) >= Duration::from_secs(5) {
                    std::process::exit(0);
                }
            }
        });
    }

    for _ in 0..8 {
        let (srv, st) = (server.clone(), state.clone());
        thread::spawn(move || {
            for req in srv.incoming_requests() {
                handle(&st, req);
            }
        });
    }

    if args.open {
        open_browser(&url);
    }
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
