//! 状态层：Tauri 命令与 parser / sync 之间的桥。
//!
//! **base_version 防陈旧写**：前端拿到的每个视图带 `base_version` = 文件内容哈希
//! （文件不存在 = 0）。任何编辑都要回传它；后端在持锁的读-改-写里重算哈希比对，
//! 不一致说明磁盘版本已被 pull / 外部任务更新 → 拒绝写入（`stale`），前端重新拉视图。
//!
//! **io 锁**：`读-改-写` 与 git pull（重写工作区文件）互斥，消除竞态窗口。
//! v1 为正确性优先，锁覆盖整个同步周期（秒级）；同步只在 30min tick / 手动 / 退出发生。
//!
//! **仓库硬约束**（同步仓约定）：不写 `_current.md`、不执行外部例行任务、
//! `#overdue` 只读（PRD D4：不可设置不可清除）。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use chrono::{Datelike, Duration, Local};
use crate::notebook::{self, NotebookDto};
use crate::notes;
use crate::stickies;

use crate::parser::{Category, Flag, Priority, TodoFile};
use crate::repo::{FileKind, DAY_TASK_SECTION};
use crate::sched::SchedMsg;
use crate::sync::{SyncEngine, SyncError};

/// 克隆位置（PRD D3：固定路径，天然可恢复的离线队列）。
pub const REPO_URL: &str = "https://github.com/your-account/sticky-sync.git";

/// 同步仓库地址解析：环境变量覆盖 > 设置面板配置 > 默认占位符。
/// 环境变量空串视为未设置（冒烟脚本可能残留空值）。
fn resolve_repo_url(env_url: Option<String>, configured: Option<String>) -> String {
    env_url
        .filter(|url| !url.is_empty())
        .or(configured)
        .unwrap_or_else(|| REPO_URL.to_string())
}

/// 环境变量覆盖（冒烟测试 / 多机部署用）：未注册 commit 前缀前，
/// 本地跑真实 UI 必须指向测试仓库，绝不推真实的同步仓。
/// app_config.json 的 repo_url（设置面板）在环境变量未设置时生效；
/// 调度器启动时读取一次，面板改动需重启应用生效。
pub fn repo_url() -> String {
    resolve_repo_url(
        std::env::var("STICKY_REPO_URL").ok(),
        crate::sync_config::configured_repo_url(),
    )
}

pub fn default_repo_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("STICKY_REPO_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    // 安卓没有 LOCALAPPDATA，temp_dir 也不可写：用应用私有 files 目录
    // （硬编码包名；P5.2 存储重构时换 tauri path API 解析）。
    #[cfg(target_os = "android")]
    {
        return PathBuf::from("/data/data/com.firoyu.sticky/files/sticky/sticky-sync");
    }
    #[cfg(not(target_os = "android"))]
    if let Some(v) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(v).join("sticky").join("sticky-sync");
    }
    std::env::temp_dir().join("sticky-sync")
}

/// 注意：DefaultHasher 的算法跨 rustc 版本不保证稳定，但 base_version 只在
/// 同一进程会话内往返（前端每次启动都重新 get_view），不受影响。
pub fn hash_text(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// 命令层错误：code 供前端分支处理，message 供展示。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CmdError {
    pub code: &'static str,
    pub message: String,
}

impl CmdError {
    pub(crate) fn stale() -> Self {
        CmdError { code: "stale", message: "文件已被远端更新，请刷新后重试".into() }
    }
    fn repo_not_ready() -> Self {
        CmdError { code: "repo_not_ready", message: "仓库尚未克隆完成".into() }
    }
    pub(crate) fn bad_request(m: impl Into<String>) -> Self {
        CmdError { code: "bad_request", message: m.into() }
    }
    pub(crate) fn internal(m: impl Into<String>) -> Self {
        CmdError { code: "internal", message: m.into() }
    }
}

impl From<SyncError> for CmdError {
    fn from(e: SyncError) -> Self {
        CmdError { code: "git", message: e.to_string() }
    }
}

/// 角标状态（PRD F10）：前端据此渲染同步指示。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SyncUiState {
    Idle,
    Syncing,
    /// 断网 / push 失败：本地提交积压，等自动补推
    Offline { unpushed: usize },
    /// rebase 真冲突：本地修改保留，等人工处理（重试 / 打开仓库文件夹）
    Conflict { message: String },
    /// 冲突已语义自动合并并推送：角标提示一次，不阻塞任何后续流程
    Merged { files: Vec<String> },
    Error { message: String },
}

/// 同步健康快照（P0）：保存三态 + 队列深度 + 上次同步周期完成时刻。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncHealthDto {
    pub state: SyncUiState,
    pub pending_edits: usize,
    pub queue_depth: usize,
    /// 上次同步周期完成时刻（"HH:MM" 本地时区）；启动后尚未跑过周期为 None。
    pub last_cycle_at: Option<String>,
}

/// `.machines/<tag>.json` 单机状态（P0 状态面板：各机版本/最后在线/队列深度）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct MachineStatusDto {
    pub tag: String,
    pub version: Option<String>,
    pub last_seen: Option<String>,
    pub os: Option<String>,
    pub queue_depth: Option<u64>,
}


/// base_version（u64 内容哈希）跨界序列化为字符串：JSON Number 经 JS 往返
/// 丢失精度（> 2^53），数值回传后必然 stale（2026-09-10 实测：勾选静默丢失）。
fn u64_str<S: serde::Serializer>(v: &u64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&v.to_string())
}

#[derive(Debug, serde::Serialize)]
pub struct ViewDto {
    pub notebook_id: String,
    pub sources: Vec<TaskSource>,
    /// "day" | "week"
    pub kind: String,
    /// 当前所选日期，YYYY-MM-DD
    pub date: String,
    pub rel_path: String,
    pub exists: bool,
    /// 文件不存在 = 0
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
    pub tasks: Vec<ViewTask>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskSource {
    pub kind: String,
    pub date: String,
    pub rel_path: String,
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct NotesDayDto {
    pub date: String,
    pub weekday: String,
    pub content: String,
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct NotesDto {
    pub kind: String,
    pub date: String,
    pub days: Vec<NotesDayDto>,
}

fn create_sticky_exclusive(path: &std::path::Path, content: &str) -> Result<(), std::io::Error> {
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Err(error) = file.write_all(content.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn create_sticky_with_retry(dir: &std::path::Path, content: &str, mut next_id: impl FnMut() -> String) -> Result<String, CmdError> {
    for _ in 0..16 {
        let id = next_id();
        let path = dir.join(format!("{id}.md"));
        match create_sticky_exclusive(&path, content) {
            Ok(()) => return Ok(id),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(CmdError::internal(format!("创建便签失败: {e}"))),
        }
    }
    Err(CmdError::internal("创建便签失败，请重试"))
}

#[derive(Debug, serde::Serialize)]
pub struct StickyDto {
    pub id: String,
    pub date: String,
    pub content: String,
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct StickiesDto {
    pub stickies: Vec<StickyDto>,
}

#[derive(Debug, serde::Serialize)]
pub struct StickyCreatedDto {
    pub id: String,
    pub date: String,
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct StickyDeletedDto {
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
    pub removed_content: String,
}

#[derive(Debug, serde::Serialize)]
pub struct ViewTask {
    #[serde(flatten)]
    pub task: crate::parser::TaskView,
    pub source: TaskSource,
}

impl std::ops::Deref for ViewTask {
    type Target = crate::parser::TaskView;
    fn deref(&self) -> &Self::Target { &self.task }
}

#[derive(Debug, serde::Serialize)]
pub struct EditResult {
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct AddResult {
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
    pub line_idx: usize,
}

/// 删除结果：带回被删原文与行号，前端 3s 撤销气泡用其精确恢复。
#[derive(Debug, serde::Serialize)]
pub struct DeleteResult {
    #[serde(serialize_with = "u64_str")]
    pub base_version: u64,
    pub line_idx: usize,
    /// 被删的原始行（任务行 + 缩进子行），原样插回即恢复
    pub removed: Vec<String>,
}

/// F14「昨天还有 N 项」的只读条目。
#[derive(Debug, serde::Serialize)]
pub struct LeftoverDto {
    pub line_idx: usize,
    pub content: String,
    pub priority: Option<Priority>,
    pub category: Category,
}

#[derive(Debug, serde::Serialize)]
pub struct LeftoversDto {
    pub date: String,
    pub count: usize,
    pub tasks: Vec<LeftoverDto>,
}

pub struct StickyStore {
    engine: SyncEngine,
    /// 串行化「读-改-写」与「同步周期」（pull 会重写工作区）
    io: Mutex<()>,
    status: Mutex<SyncUiState>,
    pending_edits: AtomicUsize,
    /// 最后一次编辑落盘的时刻：调度器据此做防抖自动保存（P1）。
    last_edit_at: Mutex<Option<std::time::Instant>>,
    /// 离线队列深度缓存 + 最近一次同步周期完成时刻（P0：由调度器每周期刷新，
    /// UI 直读缓存，不为渲染起 git 进程）。
    queue_depth: AtomicUsize,
    last_cycle_at: Mutex<Option<String>>,
    tx: Mutex<Option<Sender<SchedMsg>>>,
    /// 仓库就绪：.git 目录在 clone 中途就会出现（checkout 前），不能作就绪判据；
    /// 首运行由调度线程克隆完成后置位，避免 mid-clone 编辑被 checkout 覆盖丢失。
    repo_ready: AtomicBool,
}

impl StickyStore {
    pub fn new(repo_dir: impl Into<PathBuf>) -> Self {
        let repo_dir = repo_dir.into();
        let ready = repo_dir.join(".git").exists();
        StickyStore {
            engine: SyncEngine::new(repo_dir),
            io: Mutex::new(()),
            status: Mutex::new(SyncUiState::Idle),
            pending_edits: AtomicUsize::new(0),
            last_edit_at: Mutex::new(None),
            queue_depth: AtomicUsize::new(0),
            last_cycle_at: Mutex::new(None),
            tx: Mutex::new(None),
            repo_ready: AtomicBool::new(ready),
        }
    }

    pub fn engine(&self) -> &SyncEngine {
        &self.engine
    }

    pub fn status(&self) -> SyncUiState {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_status(&self, s: SyncUiState) {
        *self.status.lock().unwrap_or_else(|p| p.into_inner()) = s;
    }

    pub fn attach_scheduler(&self, tx: Sender<SchedMsg>) {
        *self.tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    }

    pub fn detach_scheduler(&self) {
        *self.tx.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn notify(&self, msg: SchedMsg) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = tx.send(msg);
        }
    }

    pub fn take_pending_edits(&self) -> usize {
        self.pending_edits.swap(0, Ordering::Relaxed)
    }

    /// 只读查看待同步编辑数（不取走；调度层据此判断是否需要补一轮同步）。
    pub fn pending_edit_count(&self) -> usize {
        self.pending_edits.load(Ordering::Relaxed)
    }

    /// 非命令层的批量写入（跨日流转）完成后计入待同步编辑数。
    #[cfg(windows)]
    pub(crate) fn add_pending_edits(&self, n: usize) {
        self.note_edits(n);
    }

    /// 命令层单次编辑落盘后调用：计数 + 刷新编辑时刻（防抖自动保存的依据）。
    pub(crate) fn note_edit(&self) {
        self.note_edits(1);
    }

    fn note_edits(&self, n: usize) {
        self.pending_edits.fetch_add(n, Ordering::Relaxed);
        *self.last_edit_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(std::time::Instant::now());
    }

    /// 距最后一次编辑的时长；从未编辑过返回 None。
    pub fn last_edit_elapsed(&self) -> Option<std::time::Duration> {
        self.last_edit_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|at| at.elapsed())
    }

    /// 调度器每周期结束刷新队列深度缓存 + 上次同步完成时刻（仅成功周期，
    /// 「已同步 HH:MM」是成功语义——Gemini 审查 HIGH：失败别刷时间戳）。
    pub(crate) fn set_queue_depth(&self, depth: usize) {
        self.queue_depth.store(depth, Ordering::Relaxed);
        let at = chrono::Local::now().format("%H:%M").to_string();
        *self.last_cycle_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
    }

    /// 只刷队列深度缓存（失败周期用）：时间戳保持上次成功时刻不动。
    pub(crate) fn refresh_queue_depth(&self, depth: usize) {
        self.queue_depth.store(depth, Ordering::Relaxed);
    }

    /// 同步健康快照（P0 三态指示）：UI 渲染保存三态/队列徽标/上次同步时间。
    /// pending>0=本地已存待提交；queue>0=已提交未推送；双双归零=main 已确认。
    pub fn sync_health(&self) -> SyncHealthDto {
        SyncHealthDto {
            state: self.status(),
            pending_edits: self.pending_edit_count(),
            queue_depth: self.queue_depth.load(Ordering::Relaxed),
            last_cycle_at: self
                .last_cycle_at
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        }
    }

    /// 同步仓 `.machines/*.json` 全表（P0 状态面板：各机版本/最后在线/队列深度）。
    pub fn machines_status(&self) -> Vec<MachineStatusDto> {
        let dir = self.engine.repo_dir().join(".machines");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out: Vec<MachineStatusDto> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| {
                let tag = e.path().file_stem()?.to_string_lossy().into_owned();
                let body = std::fs::read_to_string(e.path()).ok()?;
                let v: serde_json::Value = serde_json::from_str(&body).ok()?;
                Some(MachineStatusDto {
                    tag,
                    version: v.get("version").and_then(|x| x.as_str()).map(str::to_owned),
                    last_seen: v.get("lastSeen").and_then(|x| x.as_str()).map(str::to_owned),
                    os: v.get("os").and_then(|x| x.as_str()).map(str::to_owned),
                    queue_depth: v.get("queueDepth").and_then(|x| x.as_u64()),
                })
            })
            .collect();
        out.sort_by(|a, b| a.tag.cmp(&b.tag));
        out
    }

    pub(crate) fn io_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.io.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn io_mutex(&self) -> &Mutex<()> {
        &self.io
    }

    // read_scope 在桌面免锁：拉取重写工作区瞬间的撕裂读由 view-changed 指纹刷新自愈。
    // 写路径仍持锁，并由 base_version 哈希校验兜底；安卓保持读锁。
    fn read_scope(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        #[cfg(target_os = "android")]
        { return Some(self.io.lock().unwrap_or_else(|p| p.into_inner())); }
        #[cfg(not(target_os = "android"))]
        { None }
    }

    pub(crate) fn ensure_repo_ready(&self) -> Result<(), CmdError> {
        if !self.repo_ready.load(Ordering::Acquire) {
            return Err(CmdError::repo_not_ready());
        }
        Ok(())
    }

    /// 调度线程在克隆真正完成后（或启动时确认既有仓库）置位。
    pub fn mark_repo_ready(&self) {
        self.repo_ready.store(true, Ordering::Release);
    }

    /// 调度器启动时先关闭命令入口，等待本机仓库目标校验完成。
    pub(crate) fn mark_repo_not_ready(&self) {
        self.repo_ready.store(false, Ordering::Release);
    }

    fn read_file(&self, notebook: &str, kind: &FileKind) -> Result<Option<String>, CmdError> {
        let path = kind.abs_path(&notebook::root(self.engine.repo_dir(), notebook)?);
        match std::fs::read_to_string(&path) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(CmdError::internal(format!("读取 {} 失败: {e}", kind.rel_path()))),
        }
    }

    /// 缺文件时在内存套模板；编辑验证成功后才创建文件（PRD G5）。
    pub(crate) fn materialize_template(&self, kind: &FileKind) -> Result<String, CmdError> {
        let tpl_path = self.engine.repo_dir().join(kind.template_rel());
        let tpl = std::fs::read_to_string(&tpl_path).map_err(|e| {
            CmdError::internal(format!("模板 {} 缺失: {e}", kind.template_rel()))
        })?;
        Ok(kind.fill_template(&tpl))
    }

    pub fn list_notebooks(&self) -> Result<Vec<NotebookDto>, CmdError> {
        self.ensure_repo_ready()?;
        let _g = self.read_scope();
        notebook::list(self.engine.repo_dir())
    }

    pub fn save_notebook(&self, id: Option<&str>, name: &str, base_version: u64) -> Result<NotebookDto, CmdError> {
        self.ensure_repo_ready()?;
        let _g = self.io_lock();
        let book = notebook::save(self.engine.repo_dir(), id, name, base_version)?;
        self.note_edit();
        Ok(book)
    }

    pub fn get_view(&self, notebook: &str, kind: FileKind) -> Result<ViewDto, CmdError> {
        self.ensure_repo_ready()?;
        let _g = self.read_scope();
        let mut kinds = vec![kind];
        if let FileKind::Week(date) = kind {
            let monday = date.checked_sub_signed(Duration::days(i64::from(date.weekday().num_days_from_monday())))
                .ok_or_else(|| CmdError::bad_request("日期超出范围"))?;
            for offset in 0..7 {
                kinds.push(FileKind::Day(monday.checked_add_signed(Duration::days(offset))
                    .ok_or_else(|| CmdError::bad_request("日期超出范围"))?));
            }
        }
        let mut sources = Vec::new();
        let mut tasks = Vec::new();
        let mut exists = false;
        for source_kind in kinds {
            let text = self.read_file(notebook, &source_kind)?;
            exists |= text.is_some();
            let source = TaskSource {
                kind: match source_kind { FileKind::Day(_) => "day", FileKind::Week(_) => "week" }.into(),
                date: match source_kind { FileKind::Day(d) | FileKind::Week(d) => crate::repo::fmt_date(d) },
                rel_path: if notebook == notebook::DEFAULT_NOTEBOOK { source_kind.rel_path() }
                    else { format!("notebooks/{notebook}/{}", source_kind.rel_path()) },
                base_version: text.as_deref().map(hash_text).unwrap_or(0),
            };
            if let Some(text) = text {
                tasks.extend(TodoFile::parse(&text).tasks.into_iter().map(|task| ViewTask { task, source: source.clone() }));
            }
            sources.push(source);
        }
        Ok(ViewDto {
            notebook_id: notebook.into(),
            kind: sources[0].kind.clone(),
            date: sources[0].date.clone(),
            rel_path: sources[0].rel_path.clone(),
            exists,
            base_version: sources[0].base_version,
            sources,
            tasks,
        })
    }

    pub fn get_notes(&self, notebook: &str, kind: FileKind) -> Result<NotesDto, CmdError> {
        self.ensure_repo_ready()?;
        let _g = self.read_scope();
        let root = notebook::root(self.engine.repo_dir(), notebook)?;
        let today = Local::now().date_naive();
        let date = match kind { FileKind::Day(d) | FileKind::Week(d) => d };
        let candidates = match kind {
            FileKind::Day(d) => vec![d],
            FileKind::Week(d) => {
                let monday = d.checked_sub_signed(Duration::days(i64::from(d.weekday().num_days_from_monday())))
                    .ok_or_else(|| CmdError::bad_request("日期超出范围"))?;
                let days = notes::week_days(monday, today);
                if days.len() != 7 { return Err(CmdError::bad_request("日期超出范围")); }
                days
            }
        };
        let mut existing = Vec::new();
        let mut days = Vec::new();
        for d in candidates {
            let rel = notes::rel_path(d);
            let text = match std::fs::read_to_string(root.join(&rel)) {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(CmdError::internal(format!("读取 {rel} 失败: {e}"))),
            };
            let base_version = text.as_deref().map(hash_text).unwrap_or(0);
            let content = text.unwrap_or_default();
            existing.push((d, content.clone()));
            days.push(NotesDayDto {
                date: crate::repo::fmt_date(d), weekday: notes::weekday_full(d.weekday()).into(),
                content, base_version,
            });
        }
        if matches!(kind, FileKind::Week(_)) {
            let included = notes::days_to_include(&existing, today);
            days = days.into_iter().zip(existing).filter(|(_, (d, _))| included.contains(d))
                .map(|(day, _)| day).collect();
        }
        Ok(NotesDto {
            kind: match kind { FileKind::Day(_) => "day", FileKind::Week(_) => "week" }.into(),
            date: crate::repo::fmt_date(date), days,
        })
    }

    pub fn save_note(&self, notebook: &str, date: chrono::NaiveDate, content: &str, base_version: u64) -> Result<EditResult, CmdError> {
        let content = notes::validate_and_normalize(content).map_err(CmdError::bad_request)?;
        let _g = self.io_lock();
        self.ensure_repo_ready()?;
        let rel = notes::rel_path(date);
        let path = notebook::root(self.engine.repo_dir(), notebook)?.join(&rel);
        let current = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(CmdError::internal(format!("读取 {rel} 失败: {e}"))),
        };
        if current.as_deref().map(hash_text).unwrap_or(0) != base_version {
            return Err(CmdError::stale());
        }
        let version = if content.trim().is_empty() {
            match std::fs::remove_file(&path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(CmdError::internal(format!("删除 {rel} 失败: {e}"))),
            }
            0
        } else {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| CmdError::internal(format!("建目录失败: {e}")))?;
            }
            notebook::atomic_write(&path, &content)?;
            hash_text(&content)
        };
        self.note_edit();
        Ok(EditResult { base_version: version })
    }

    pub fn list_stickies(&self, notebook: &str) -> Result<StickiesDto, CmdError> {
        self.ensure_repo_ready()?;
        let _g = self.read_scope();
        let dir = notebook::root(self.engine.repo_dir(), notebook)?.join("stickies");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(StickiesDto { stickies: Vec::new() });
            }
            Err(e) => return Err(CmdError::internal(format!("读取便签目录失败: {e}"))),
        };
        let mut found = Vec::new();
        for day_entry in entries {
            let day_entry = day_entry.map_err(|e| CmdError::internal(format!("读取便签目录失败: {e}")))?;
            if !day_entry.file_type().map_err(|e| CmdError::internal(format!("读取便签失败: {e}")))?.is_dir() { continue; }
            let date = day_entry.file_name();
            let Some(date) = date.to_str() else { continue; };
            if chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err() { continue; }
            let day_entries = std::fs::read_dir(day_entry.path())
                .map_err(|e| CmdError::internal(format!("读取便签目录失败: {e}")))?;
            for entry in day_entries {
                let entry = entry.map_err(|e| CmdError::internal(format!("读取便签目录失败: {e}")))?;
                if !entry.file_type().map_err(|e| CmdError::internal(format!("读取便签失败: {e}")))?.is_file() { continue; }
                let name = entry.file_name();
                let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".md")) else { continue; };
                if !stickies::valid_id(id) { continue; }
                let content = std::fs::read_to_string(entry.path())
                    .map_err(|e| CmdError::internal(format!("读取便签失败: {e}")))?;
                found.push(StickyDto { id: id.into(), date: date.into(), base_version: hash_text(&content), content });
            }
        }
        found.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(StickiesDto { stickies: found })
    }

    pub fn add_sticky(&self, notebook: &str, content: &str) -> Result<StickyCreatedDto, CmdError> {
        let content = notes::validate_and_normalize(content).map_err(CmdError::bad_request)?;
        let _g = self.io_lock();
        self.ensure_repo_ready()?;
        let date = chrono::Local::now().date_naive();
        let dir = notebook::root(self.engine.repo_dir(), notebook)?.join(stickies::rel_dir(date));
        std::fs::create_dir_all(&dir).map_err(|e| CmdError::internal(format!("创建便签目录失败: {e}")))?;
        let id = create_sticky_with_retry(&dir, &content, stickies::new_id)?;
        self.note_edit();
        Ok(StickyCreatedDto { id, date: crate::repo::fmt_date(date), base_version: hash_text(&content) })
    }

    pub fn save_sticky(&self, notebook: &str, date: chrono::NaiveDate, id: &str, content: &str, base_version: u64) -> Result<EditResult, CmdError> {
        let content = notes::validate_and_normalize(content).map_err(CmdError::bad_request)?;
        if !stickies::valid_id(id) { return Err(CmdError::bad_request("无效的便签 ID")); }
        let _g = self.io_lock();
        self.ensure_repo_ready()?;
        let path = notebook::root(self.engine.repo_dir(), notebook)?.join(stickies::rel_path(date, id));
        let current = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(CmdError { code: "stale", message: "便签已不存在，请刷新后重试".into() }),
            Err(e) => return Err(CmdError::internal(format!("读取便签失败: {e}"))),
        };
        if hash_text(&current) != base_version { return Err(CmdError::stale()); }
        notebook::atomic_write(&path, &content)?;
        self.note_edit();
        Ok(EditResult { base_version: hash_text(&content) })
    }

    pub fn delete_sticky(&self, notebook: &str, date: chrono::NaiveDate, id: &str, base_version: u64) -> Result<StickyDeletedDto, CmdError> {
        if !stickies::valid_id(id) { return Err(CmdError::bad_request("无效的便签 ID")); }
        let _g = self.io_lock();
        self.ensure_repo_ready()?;
        let path = notebook::root(self.engine.repo_dir(), notebook)?.join(stickies::rel_path(date, id));
        let content = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(CmdError { code: "stale", message: "便签已不存在，请刷新后重试".into() }),
            Err(e) => return Err(CmdError::internal(format!("读取便签失败: {e}"))),
        };
        if hash_text(&content) != base_version { return Err(CmdError::stale()); }
        std::fs::remove_file(&path).map_err(|e| CmdError::internal(format!("删除便签失败: {e}")))?;
        self.note_edit();
        Ok(StickyDeletedDto { base_version, removed_content: content })
    }

    pub fn restore_sticky(&self, notebook: &str, date: chrono::NaiveDate, id: &str, content: &str) -> Result<EditResult, CmdError> {
        let content = notes::validate_and_normalize(content).map_err(CmdError::bad_request)?;
        if !stickies::valid_id(id) { return Err(CmdError::bad_request("无效的便签 ID")); }
        let _g = self.io_lock();
        self.ensure_repo_ready()?;
        let path = notebook::root(self.engine.repo_dir(), notebook)?.join(stickies::rel_path(date, id));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| CmdError::internal(format!("创建便签目录失败: {e}")))?;
        }
        match create_sticky_exclusive(&path, &content) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(CmdError { code: "stale", message: "便签已存在，无法撤销恢复".into() }),
            Err(e) => return Err(CmdError::internal(format!("恢复便签失败: {e}"))),
        }
        self.note_edit();
        Ok(EditResult { base_version: hash_text(&content) })
    }

    /// 核心：持锁读-改-写 + base_version 校验 + pending_edits 计数（供 commit message 汇总）。
    fn edit<F>(&self, notebook: &str, kind: &FileKind, base_version: u64, f: F) -> Result<u64, CmdError>
    where
        F: FnOnce(&mut TodoFile) -> Result<(), String>,
    {
        self.ensure_repo_ready()?;
        let _g = self.io_lock();
        let (text, created_now) = match self.read_file(notebook, kind)? {
            Some(t) => {
                if base_version == 0 {
                    // 前端以为是新建，但文件已存在（别端先建了）
                    return Err(CmdError::stale());
                }
                (t, false)
            }
            None => {
                if base_version != 0 {
                    // 前端基于旧内容，但文件已消失
                    return Err(CmdError::stale());
                }
                // 刚套模板建出的文件内容当然不等于 base_version(0)，跳过哈希校验
                (self.materialize_template(kind)?, true)
            }
        };
        if !created_now && hash_text(&text) != base_version {
            return Err(CmdError::stale());
        }
        let mut file = TodoFile::parse(&text);
        f(&mut file).map_err(CmdError::bad_request)?;
        let out = file.serialize();
        // 空操作短路（v0.8）：闭包幂等成功但字节无变化（如同态 set_status、
        // 重复 remove_flag）时不写盘、不计 pending，版本原样返回。
        if !created_now && out == text {
            return Ok(base_version);
        }
        let path = kind.abs_path(&notebook::root(self.engine.repo_dir(), notebook)?);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CmdError::internal(format!("建目录失败: {e}")))?;
        }
        notebook::atomic_write(&path, &out)?;
        self.note_edit();
        Ok(hash_text(&out))
    }

    /// 服务端时钟：一次状态手术只读一次（手术内结算与写 ts 用同一值）。
    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// 番茄状态入口：paused 仅允许取消完成，运行中不可暂停。
    pub fn set_task_status(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        target: crate::parser::TaskStatus,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        let bv = self.edit(notebook, kind, base_version, move |f| {
            let now = Self::unix_now();
            if target == crate::parser::TaskStatus::Paused
                && f.status_at(line_idx)? != crate::parser::TaskStatus::Done {
                return Err("仅完成任务可恢复为闲置，番茄钟不可暂停".into());
            }
            f.set_status_at(line_idx, target, now)
        })?;
        Ok(EditResult { base_version: bv })
    }

    /// 段已终止、不存在或尚未到期时返回当前版本；只有实际结算才校验写入版本。
    pub fn settle_pomo(
        &self, notebook: &str, kind: &FileKind, line_idx: usize,
        base_version: u64, expected_ts: u64,
    ) -> Result<EditResult, CmdError> {
        self.ensure_repo_ready()?;
        let _g = self.io_lock();
        let now = Self::unix_now();
        let Some(text) = self.read_file(notebook, kind)? else {
            return Ok(EditResult { base_version: 0 });
        };
        let current = hash_text(&text);
        let mut file = TodoFile::parse(&text);
        if !file.settle_pomo_at(line_idx, expected_ts, now) {
            return Ok(EditResult { base_version: current });
        }
        if current != base_version {
            return Err(CmdError::stale());
        }
        let out = file.serialize();
        let path = kind.abs_path(&notebook::root(self.engine.repo_dir(), notebook)?);
        notebook::atomic_write(&path, &out)?;
        self.note_edit();
        Ok(EditResult { base_version: hash_text(&out) })
    }

    /// 勾选完成时结算到期段；取消完成恢复闲置，保留番茄数。
    pub fn set_checked(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        checked: bool,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        let bv = self.edit(notebook, kind, base_version, move |f| {
            let now = Self::unix_now();
            let cur = f.status_at(line_idx)?;
            match (checked, cur) {
                (true, _) => f.set_status_at(line_idx, crate::parser::TaskStatus::Done, now),
                (false, crate::parser::TaskStatus::Done) => {
                    f.set_status_at(line_idx, crate::parser::TaskStatus::Paused, now)
                }
                (false, _) => Ok(()),
            }
        })?;
        Ok(EditResult { base_version: bv })
    }

    pub fn set_category(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        cat: Option<Category>,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        let bv = self.edit(notebook, kind, base_version, |f| f.set_category(line_idx, cat))?;
        Ok(EditResult { base_version: bv })
    }

    pub fn set_priority(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        prio: Option<Priority>,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        let bv = self.edit(notebook, kind, base_version, |f| f.set_priority(line_idx, prio))?;
        Ok(EditResult { base_version: bv })
    }

    /// 状态标签。`#overdue` 只读（PRD D4）——不可设置、不可清除。
    /// 旧 doing 开关仅可开始；关闭运行任务拒绝，其余关闭请求幂等无操作。
    pub fn set_flag(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        flag: Flag,
        on: bool,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        if flag == Flag::Overdue {
            return Err(CmdError::bad_request("#overdue 只读：由外部例行任务维护"));
        }
        let bv = self.edit(notebook, kind, base_version, move |f| {
            let now = Self::unix_now();
            let cur = f.status_at(line_idx)?;
            match (on, cur) {
                (true, _) => f.set_status_at(line_idx, crate::parser::TaskStatus::Doing, now),
                (false, crate::parser::TaskStatus::Doing) => {
                    Err("番茄钟不可暂停".into())
                }
                (false, _) => Ok(()),
            }
        })?;
        Ok(EditResult { base_version: bv })
    }

    /// 内容替换（可选子行三态：None 保留旧子行 / Some([]) 清空 / Some(vec) 替换）。
    pub fn set_content(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        content: &str,
        sub_lines: Option<Vec<String>>,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        let bv = self.edit(notebook, kind, base_version, move |f| {
            f.set_content(line_idx, content)?;
            // 行内手术先行（行号不变），子行整块替换随后（行数变化触发全量重建）
            if let Some(subs) = sub_lines.as_deref() {
                f.replace_sub_lines(line_idx, subs)?;
            }
            Ok(())
        })?;
        Ok(EditResult { base_version: bv })
    }

    pub fn delete_task(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        base_version: u64,
    ) -> Result<DeleteResult, CmdError> {
        let mut removed = Vec::new();
        let bv = self.edit(notebook, kind, base_version, |f| {
            let now = Self::unix_now();
            removed = f.delete_task_at(line_idx, now)?;
            Ok(())
        })?;
        Ok(DeleteResult { base_version: bv, line_idx, removed })
    }

    /// 撤销删除：把 delete_task 返回的原始行原样插回原行号。
    pub fn restore_deleted(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        removed: Vec<String>,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        if removed.is_empty() {
            return Err(CmdError::bad_request("没有可恢复的行"));
        }
        let bv = self.edit(notebook, kind, base_version, |f| {
            f.insert_lines_at(line_idx, removed.clone());
            Ok(())
        })?;
        Ok(EditResult { base_version: bv })
    }

    /// `#blocked` 写入（PRD F7）；None = 移除（连带原因）。
    pub fn set_blocked(
        &self, notebook: &str,
        kind: &FileKind,
        line_idx: usize,
        reason: Option<&str>,
        base_version: u64,
    ) -> Result<EditResult, CmdError> {
        let bv = self.edit(notebook, kind, base_version, |f| f.set_blocked(line_idx, reason))?;
        Ok(EditResult { base_version: bv })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_task(
        &self, notebook: &str,
        kind: &FileKind,
        cat: Category,
        prio: Priority,
        text: &str,
        subs: &[String],
        base_version: u64,
    ) -> Result<AddResult, CmdError> {
        let section = match kind {
            FileKind::Day(_) => DAY_TASK_SECTION,
            FileKind::Week(_) => crate::repo::WEEK_TASK_SECTION,
        };
        let mut line = usize::MAX;
        let bv = self.edit(notebook, kind, base_version, |f| {
            line = f.add_task(section, cat, prio, text, subs)?;
            Ok(())
        })?;
        Ok(AddResult { base_version: bv, line_idx: line })
    }

    /// F14：昨天未完成条目（只读，含同文件内去重——设计方案 N1 保守版）。
    pub fn get_yesterday_leftovers(&self, notebook: &str, today: chrono::NaiveDate) -> Result<LeftoversDto, CmdError> {
        self.ensure_repo_ready()?;
        let yesterday = FileKind::Day(today - Duration::days(1));
        let _g = self.read_scope();
        let text = self.read_file(notebook, &yesterday)?;
        let mut seen = std::collections::HashSet::new();
        let mut tasks = Vec::new();
        if let Some(t) = text {
            for v in TodoFile::parse(&t).tasks {
                if v.checked || !seen.insert(v.content.clone()) {
                    continue;
                }
                tasks.push(LeftoverDto {
                    line_idx: v.line_idx,
                    content: v.content,
                    priority: v.priority,
                    category: v.category,
                });
            }
        }
        let count = tasks.len();
        Ok(LeftoversDto { date: yesterday.rel_path(), count, tasks })
    }

    /// F14「复制到今天」：复制 文本+优先级+分类+子行（D5——#overdue 等状态是
    /// 旧日期的，不带；v0.8 起子行随主行一起复制）。昨日原条目不动。
    /// base_version 校验的是**今天**的文件。
    pub fn copy_leftover_to_today(
        &self, notebook: &str,
        today: chrono::NaiveDate,
        line_idx: usize,
        base_version: u64,
    ) -> Result<AddResult, CmdError> {
        let yesterday = FileKind::Day(today - Duration::days(1));
        let (content, prio, cat, subs) = {
            let _g = self.io_lock();
            let text = self
                .read_file(notebook, &yesterday)?
                .ok_or_else(|| CmdError::bad_request("昨日文件不存在"))?;
            let f = TodoFile::parse(&text);
            let t = f
                .tasks
                .iter()
                .find(|t| t.line_idx == line_idx)
                .ok_or_else(|| CmdError::bad_request("line 不是昨日任务行"))?;
            (t.content.clone(), t.priority, t.category, t.sub_lines.clone())
        };
        let today_kind = FileKind::Day(today);
        let mut line = usize::MAX;
        let bv = self.edit(notebook, &today_kind, base_version, |f| {
            line = f.add_task(DAY_TASK_SECTION, cat, prio.unwrap_or(Priority::P1), &content, &subs)?;
            if prio.is_none() {
                f.set_priority(line, None)?;
            }
            Ok(())
        })?;
        Ok(AddResult { base_version: bv, line_idx: line })
    }

    /// 手动同步（F20）：调度器立即走完整周期。
    pub fn request_sync_now(&self) {
        self.notify(SchedMsg::SyncNow);
    }

    /// Compare journal files around a sync in every notebook, including
    /// historical days currently open in the UI.
    pub fn watched_fingerprints(&self, _today: chrono::NaiveDate) -> Vec<(String, u64)> {
        fn visit(root: &std::path::Path, path: &std::path::Path, out: &mut Vec<(String, u64)>) {
            let Ok(entries) = std::fs::read_dir(path) else { return; };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else { continue; };
                if kind.is_dir() { visit(root, &path, out); }
                else if kind.is_file() && (path.extension().is_some_and(|e| e == "md") || entry.file_name() == "notebook.json") {
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        out.push((path.strip_prefix(root).unwrap().to_string_lossy().into_owned(), hash_text(&text)));
                    }
                }
            }
        }
        let root = self.engine.repo_dir();
        let mut out = Vec::new();
        for dir in ["days", "weeks", "notes", "stickies", "notebooks"] { visit(root, &root.join(dir), &mut out); }
        out.sort();
        out
    }

}

/// 视图 → 文件（"day" | "week"）。按 date（YYYY-MM-DD）定位日或所属周；
/// 缺省/空 = 今天。
pub fn resolve_kind(word: &str, date: Option<&str>) -> Result<FileKind, CmdError> {
    let day = match date {
        None | Some("") => Local::now().date_naive(),
        Some(s) => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .map_err(|_| CmdError::bad_request("date 应为 YYYY-MM-DD"))?,
    };
    match word {
        "day" => Ok(FileKind::Day(day)),
        "week" => Ok(FileKind::Week(day)),
        _ => Err(CmdError::bad_request("未知视图类型，应为 day | week")),
    }
}

pub fn parse_category(word: Option<&str>) -> Result<Option<Category>, CmdError> {
    match word {
        None | Some("") => Ok(None),
        Some("work") => Ok(Some(Category::Work)),
        Some("personal") => Ok(Some(Category::Personal)),
        Some(other) => Err(CmdError::bad_request(format!("未知分类: {other}（应为 work | personal | null）"))),
    }
}

pub fn parse_priority(word: Option<&str>) -> Result<Option<Priority>, CmdError> {
    match word {
        None | Some("") => Ok(None),
        Some(s) => match s {
            "P0" => Ok(Some(Priority::P0)),
            "P1" => Ok(Some(Priority::P1)),
            "P2" => Ok(Some(Priority::P2)),
            "P3" => Ok(Some(Priority::P3)),
            other => Err(CmdError::bad_request(format!("未知优先级: {other}（应为 P0-P3 | null）"))),
        },
    }
}

pub fn parse_flag(word: &str) -> Result<Flag, CmdError> {
    match word {
        "doing" => Ok(Flag::Doing),
        "overdue" => Ok(Flag::Overdue),
        other => Err(CmdError::bad_request(format!("未知标签: {other}（应为 doing）"))),
    }
}

/// v0.8 set_status 的目标态：doing | paused | done。todo 是一次性初始态，
/// 一旦离开永不回归（任何命令不可选）。
pub fn parse_status(word: &str) -> Result<crate::parser::TaskStatus, CmdError> {
    match word {
        "doing" => Ok(crate::parser::TaskStatus::Doing),
        "paused" => Ok(crate::parser::TaskStatus::Paused),
        "done" => Ok(crate::parser::TaskStatus::Done),
        "todo" => Err(CmdError::bad_request("待开始是一次性初始状态，一旦离开不可恢复")),
        other => Err(CmdError::bad_request(format!("未知状态: {other}（应为 doing | paused | done）"))),
    }
}

/// Tauri 管理的状态句柄。
pub type StoreState = Arc<StickyStore>;

#[cfg(test)]
mod sticky_tests {
    use super::*;
    use chrono::NaiveDate;

    fn setup() -> (tempfile::TempDir, StickyStore, NaiveDate) {
        let dir = tempfile::tempdir().unwrap();
        let store = StickyStore::new(dir.path());
        store.mark_repo_ready();
        (dir, store, NaiveDate::from_ymd_opt(2024, 9, 30).unwrap())
    }

    fn write_sticky(store: &StickyStore, day: NaiveDate, id: &str, content: &str) -> u64 {
        let path = store.engine.repo_dir().join(stickies::rel_path(day, id));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        hash_text(content)
    }

    #[test]
    fn exclusive_creation_retries_a_collision() {
        let dir = tempfile::tempdir().unwrap();
        let first = "1727687133123-3fa2b91c";
        let second = "1727687133123-3fa2b91d";
        std::fs::write(dir.path().join(format!("{first}.md")), "original").unwrap();
        let mut ids = [first, second].into_iter();
        let id = create_sticky_with_retry(dir.path(), "new", || ids.next().unwrap().into()).unwrap();
        assert_eq!(id, second);
        assert_eq!(std::fs::read_to_string(dir.path().join(format!("{first}.md"))).unwrap(), "original");
        assert_eq!(std::fs::read_to_string(dir.path().join(format!("{second}.md"))).unwrap(), "new");
    }

    #[test]
    fn add_save_list_multiline_and_empty_roundtrip() {
        let (_dir, store, day) = setup();
        let old_id = "1727687133123-3fa2b91c";
        write_sticky(&store, day, old_id, "old");
        assert_ne!(hash_text(""), 0);
        let empty = store.add_sticky("default", "").unwrap();
        assert_eq!(empty.base_version, hash_text(""));
        let made = store.add_sticky("default", "a\r\nb").unwrap();
        let today = Local::now().date_naive();
        let today_text = crate::repo::fmt_date(today);
        let list = store.list_stickies("default").unwrap();
        assert_eq!(list.stickies.len(), 3);
        assert_eq!(list.stickies.iter().find(|s| s.id == old_id).unwrap().date, "2024-09-30");
        for created in [&empty, &made] {
            assert_eq!(created.date, today_text);
            assert_eq!(list.stickies.iter().find(|s| s.id == created.id).unwrap().date, today_text);
            assert!(store.engine.repo_dir().join(stickies::rel_path(today, &created.id)).exists());
        }
        assert_eq!(list.stickies.iter().find(|s| s.id == empty.id).unwrap().base_version, empty.base_version);
        assert_eq!(list.stickies.iter().find(|s| s.id == made.id).unwrap().content, "a\nb");
        let saved = store.save_sticky("default", today, &made.id, "new\nline", made.base_version).unwrap();
        let listed = store.list_stickies("default").unwrap();
        assert_eq!(listed.stickies.iter().find(|s| s.id == made.id).unwrap().base_version, saved.base_version);
        assert_eq!(store.take_pending_edits(), 3);
        assert!(listed.stickies.windows(2).all(|w| w[0].id <= w[1].id));
    }

    #[test]
    fn stale_save_and_missing_file_are_rejected() {
        let (_dir, store, day) = setup();
        let id = "1727687133123-3fa2b91c";
        let base_version = write_sticky(&store, day, id, "one");
        store.save_sticky("default", day, id, "two", base_version).unwrap();
        assert_eq!(store.save_sticky("default", day, id, "three", base_version).unwrap_err().code, "stale");
        std::fs::remove_file(store.engine.repo_dir().join(stickies::rel_path(day, id))).unwrap();
        let error = store.save_sticky("default", day, id, "three", hash_text("two")).unwrap_err();
        assert_eq!(error.code, "stale");
        assert!(error.message.contains("已不存在"));
    }

    #[test]
    fn delete_restore_roundtrip_and_existing_restore_is_stale() {
        let (_dir, store, day) = setup();
        let id = "1727687133123-3fa2b91c";
        let base_version = write_sticky(&store, day, id, "old\ntext");
        let removed = store.delete_sticky("default", day, id, base_version).unwrap();
        assert_eq!(removed.removed_content, "old\ntext");
        assert!(store.list_stickies("default").unwrap().stickies.is_empty());
        let restored = store.restore_sticky("default", day, id, &removed.removed_content).unwrap();
        assert_eq!(restored.base_version, base_version);
        let error = store.restore_sticky("default", day, id, "replacement").unwrap_err();
        assert_eq!(error.code, "stale");
        assert_eq!(error.message, "便签已存在，无法撤销恢复");
        assert_eq!(store.take_pending_edits(), 2);
    }

    #[test]
    fn invalid_ids_are_bad_requests() {
        let (_dir, store, day) = setup();
        write_sticky(&store, day, "1727687133123-3fa2b91c", "valid");
        for id in ["../x", "1727687133123-3FA2B91C", "172768713312-3fa2b91c"] {
            assert_eq!(store.save_sticky("default", day, id, "", 0).unwrap_err().code, "bad_request");
            assert_eq!(store.delete_sticky("default", day, id, 0).unwrap_err().code, "bad_request");
            assert_eq!(store.restore_sticky("default", day, id, "").unwrap_err().code, "bad_request");
        }
    }

    #[test]
    fn watched_fingerprints_include_default_and_notebook_stickies() {
        let (dir, store, day) = setup();
        let before = store.watched_fingerprints(day);
        let first = store.add_sticky("default", "default").unwrap();
        let book = notebook::save(dir.path(), None, "测试", 0).unwrap();
        let second = store.add_sticky(&book.id, "notebook").unwrap();
        let after = store.watched_fingerprints(day);
        assert_ne!(before, after);
        let today = Local::now().date_naive();
        assert!(after.iter().any(|(p, _)| p.replace('\\', "/") == stickies::rel_path(today, &first.id)));
        assert!(after.iter().any(|(p, _)| p.replace('\\', "/") == format!("notebooks/{}/{}", book.id, stickies::rel_path(today, &second.id))));
    }

    #[test]
    fn list_merges_dates_and_skips_invalid_dirs() {
        let (_dir, store, _day) = setup();
        let old_day = NaiveDate::from_ymd_opt(2024, 9, 1).unwrap();
        let old_id = "1725148800000-3fa2b91c";
        write_sticky(&store, old_day, old_id, "old");
        let invalid_dir = store.engine.repo_dir().join("stickies/not-a-date");
        std::fs::create_dir_all(&invalid_dir).unwrap();
        std::fs::write(invalid_dir.join("x.md"), "ignored").unwrap();
        let created = store.add_sticky("default", "new").unwrap();
        let list = store.list_stickies("default").unwrap();
        assert_eq!(list.stickies.len(), 2);
        assert_eq!(list.stickies[0].id, old_id);
        assert_eq!(list.stickies[0].date, "2024-09-01");
        assert_eq!(list.stickies[1].id, created.id);
        assert_eq!(list.stickies[1].date, created.date);
    }

    #[test]
    fn created_dto_reports_today() {
        let (_dir, store, _day) = setup();
        let created = store.add_sticky("default", "new").unwrap();
        assert_eq!(created.date, crate::repo::fmt_date(Local::now().date_naive()));
    }

    #[test]
    fn missing_stickies_root_is_empty() {
        let (_dir, store, _day) = setup();
        assert!(store.list_stickies("default").unwrap().stickies.is_empty());
    }

    #[test]
    fn repo_url_prefers_env_over_configured() {
        assert_eq!(
            resolve_repo_url(
                Some("https://github.com/smoke/test-sync.git".into()),
                Some("https://github.com/real/work-sync.git".into()),
            ),
            "https://github.com/smoke/test-sync.git"
        );
    }

    #[test]
    fn repo_url_empty_env_falls_back_to_configured() {
        assert_eq!(
            resolve_repo_url(
                Some(String::new()),
                Some("https://github.com/real/work-sync.git".into()),
            ),
            "https://github.com/real/work-sync.git"
        );
    }

    #[test]
    fn repo_url_uses_configured_before_placeholder() {
        assert_eq!(
            resolve_repo_url(None, Some("https://github.com/real/work-sync.git".into())),
            "https://github.com/real/work-sync.git"
        );
    }

    #[test]
    fn repo_url_falls_back_to_placeholder() {
        assert_eq!(resolve_repo_url(None, None), REPO_URL);
    }
}
