//! Codex 对话的登录方式（model_provider）迁移。
//!
//! Codex 桌面版恢复旧对话时会沿用对话创建时记录的 provider，而不是 config.toml 当前的
//! provider。于是在「账号登录」下创建的对话（openai）切到 API 后会被发往 api.openai.com，
//! 反之亦然。切换登录方式后，这里把其他方式下的对话改记为当前 provider：
//! - `state_N.sqlite` 的 `threads.model_provider`（桌面版列表/恢复读这里）；
//! - 会话 rollout 文件首行 `session_meta.payload.model_provider`（同长度时原地改写，否则流式重写）。
//! 改动前先备份数据库和每个被改文件的原始首行，迁移只在桌面版退出时进行。

use crate::*;
use rusqlite::{params_from_iter, Connection};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, SeekFrom};

/// DeepSeek 原生模型不能迁到 GPT 中转或官方账号，反之亦然。
const NEVER_MIGRATED_PROVIDERS: &[&str] = &["deepseek"];
const MIGRATION_BACKUP_DIR: &str = "varswitch-thread-migrations";
#[cfg(target_os = "macos")]
const CODEX_DESKTOP_BUNDLE_ID: &str = "com.openai.codex";

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexThreadMigrationPlan {
    pub(crate) target_provider: String,
    /// provider -> 对话数
    pub(crate) from_providers: BTreeMap<String, usize>,
    pub(crate) thread_count: usize,
    pub(crate) desktop_running: bool,
    /// 当前平台能否自动退出并重新打开桌面版
    pub(crate) can_restart_desktop: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexThreadMigrationResult {
    pub(crate) target_provider: String,
    pub(crate) threads_migrated: usize,
    pub(crate) files_rewritten: usize,
    pub(crate) backup_dir: String,
    pub(crate) desktop_restarted: bool,
}

/// 当前 Codex 使用的状态库：取版本号最大的 `state_N.sqlite`。
pub(crate) fn codex_state_db_path(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let version = name.strip_prefix("state_")?.strip_suffix(".sqlite")?.parse::<u32>().ok()?;
            Some((version, entry.path()))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, path)| path)
}

fn open_state_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("打开 Codex 状态库失败: {e}"))?;
    conn.busy_timeout(Duration::from_secs(10))
        .map_err(|e| format!("设置状态库等待时间失败: {e}"))?;
    Ok(conn)
}

/// 需要迁移的来源 provider：除当前 provider 和 DeepSeek 以外的全部。当前是 DeepSeek 时不迁移。
pub(crate) fn migratable_providers(target: &str, counts: &BTreeMap<String, usize>) -> BTreeMap<String, usize> {
    if target.trim().is_empty() || NEVER_MIGRATED_PROVIDERS.contains(&target) {
        return BTreeMap::new();
    }
    counts
        .iter()
        .filter(|(provider, count)| {
            **count > 0 && provider.as_str() != target && !NEVER_MIGRATED_PROVIDERS.contains(&provider.as_str())
        })
        .map(|(provider, count)| (provider.clone(), *count))
        .collect()
}

fn provider_counts(conn: &Connection) -> Result<BTreeMap<String, usize>, String> {
    let mut statement = conn
        .prepare("SELECT model_provider, COUNT(*) FROM threads GROUP BY model_provider")
        .map_err(|e| format!("读取对话列表失败: {e}"))?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize)))
        .map_err(|e| format!("读取对话列表失败: {e}"))?;
    rows.collect::<Result<BTreeMap<_, _>, _>>()
        .map_err(|e| format!("读取对话列表失败: {e}"))
}

fn current_codex_provider(dir: &Path) -> String {
    let config = fs::read_to_string(dir.join("config.toml")).unwrap_or_default();
    let provider = toml_line_value(&config, "model_provider");
    // 未配置 model_provider 时 Codex 默认使用 openai
    if provider.trim().is_empty() {
        "openai".into()
    } else {
        provider.trim().to_string()
    }
}

pub(crate) fn codex_thread_migration_plan_at(
    dir: &Path,
    desktop_running: bool,
) -> Result<Option<CodexThreadMigrationPlan>, String> {
    let Some(db_path) = codex_state_db_path(dir) else {
        return Ok(None);
    };
    let target = current_codex_provider(dir);
    let from = migratable_providers(&target, &provider_counts(&open_state_db(&db_path)?)?);
    let thread_count = from.values().sum();
    if thread_count == 0 {
        return Ok(None);
    }
    Ok(Some(CodexThreadMigrationPlan {
        target_provider: target,
        from_providers: from,
        thread_count,
        desktop_running,
        can_restart_desktop: cfg!(target_os = "macos"),
    }))
}

/// rollout 文件名 `rollout-<YYYY-MM-DDTHH-MM-SS>-<thread uuid>[_<segment uuid>].jsonl` 中的对话 ID。
pub(crate) fn rollout_thread_id(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = rest.get(20..56)?;
    (id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(id)
}

fn collect_rollout_files(root: &Path, ids: &BTreeSet<String>, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_rollout_files(&path, ids, out);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if rollout_thread_id(name).is_some_and(|id| ids.contains(id)) {
                out.push(path);
            }
        }
    }
}

fn read_first_line(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    let mut first = String::new();
    BufReader::new(file)
        .read_line(&mut first)
        .map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    Ok(first.trim_end_matches(['\n', '\r']).to_string())
}

/// 改写 rollout 首行中的 provider；返回原始首行（未改动时为 None）。
pub(crate) fn rewrite_rollout_provider(
    path: &Path,
    from: &BTreeSet<String>,
    target: &str,
) -> Result<Option<String>, String> {
    let original = read_first_line(path)?;
    let Ok(mut meta) = serde_json::from_str::<Value>(original.trim_end()) else {
        return Ok(None);
    };
    let Some(payload) = meta.get_mut("payload").and_then(Value::as_object_mut) else {
        return Ok(None);
    };
    match payload.get("model_provider").and_then(Value::as_str) {
        Some(provider) if from.contains(provider) => {}
        _ => return Ok(None),
    }
    payload.insert("model_provider".into(), Value::String(target.into()));
    let updated = serde_json::to_string(&meta).map_err(|e| e.to_string())?;
    replace_first_line(path, original.len(), updated)?;
    Ok(Some(original))
}

/// 把长度为 `old_len` 的首行替换为 `line`。
fn replace_first_line(path: &Path, old_len: usize, mut line: String) -> Result<(), String> {
    if line.len() <= old_len {
        // 同长或更短：用空白补齐后原地覆盖首行（JSON 允许尾随空白），无需重写整个文件。
        line.push_str(&" ".repeat(old_len - line.len()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        file.write_all(line.as_bytes())
            .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
        file.sync_all().map_err(|e| e.to_string())?;
    } else {
        let tmp = path.with_extension("jsonl.varswitch-tmp");
        let result = (|| -> std::io::Result<()> {
            let mut reader = BufReader::new(fs::File::open(path)?);
            let mut skipped = Vec::new();
            reader.read_until(b'\n', &mut skipped)?;
            let mut out = std::io::BufWriter::new(fs::File::create(&tmp)?);
            out.write_all(line.as_bytes())?;
            out.write_all(b"\n")?;
            std::io::copy(&mut reader, &mut out)?;
            out.flush()?;
            out.get_ref().sync_all()?;
            if let Ok(meta) = fs::metadata(path) {
                fs::set_permissions(&tmp, meta.permissions())?;
            }
            fs::rename(&tmp, path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&tmp);
            return Err(format!("重写 {} 失败: {error}", path.display()));
        }
    }
    Ok(())
}

/// 执行迁移（调用方保证桌面版已退出）。
pub(crate) fn migrate_codex_threads_at(dir: &Path) -> Result<(usize, usize, PathBuf), String> {
    let db_path = codex_state_db_path(dir).ok_or("未找到 Codex 状态库")?;
    let target = current_codex_provider(dir);
    let mut conn = open_state_db(&db_path)?;
    let from: BTreeSet<String> = migratable_providers(&target, &provider_counts(&conn)?)
        .into_keys()
        .collect();
    let stamp = backup_stamp();
    let backup_dir = dir.join(MIGRATION_BACKUP_DIR).join(&stamp);
    if from.is_empty() {
        return Ok((0, 0, backup_dir));
    }
    fs::create_dir_all(&backup_dir).map_err(|e| format!("创建备份目录失败: {e}"))?;
    let db_backup = backup_dir.join(db_path.file_name().unwrap_or_default());
    conn.execute("VACUUM INTO ?1", [db_backup.to_string_lossy().to_string()])
        .map_err(|e| format!("备份 Codex 状态库失败: {e}"))?;

    let placeholders = vec!["?"; from.len()].join(",");
    let ids: BTreeSet<String> = {
        let mut statement = conn
            .prepare(&format!("SELECT id FROM threads WHERE model_provider IN ({placeholders})"))
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(params_from_iter(from.iter()), |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };

    // 先改文件并记录原始首行，再在事务中改库；文件改写失败时不动数据库。
    let mut files = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        collect_rollout_files(&dir.join(sub), &ids, &mut files);
    }
    let mut originals = serde_json::Map::new();
    let mut failure = None;
    for file in &files {
        match rewrite_rollout_provider(file, &from, &target) {
            Ok(Some(original)) => {
                originals.insert(file.to_string_lossy().to_string(), Value::String(original));
            }
            Ok(None) => {}
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let manifest = serde_json::json!({
        "target_provider": target,
        "from_providers": from,
        "state_db": db_path,
        "rollout_first_lines": originals,
    });
    let _ = write_private_file(
        &backup_dir.join("manifest.json"),
        &serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    );
    if let Some(error) = failure {
        restore_rollout_first_lines(&originals);
        return Err(format!("{error}；已还原改动过的会话文件"));
    }

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut values: Vec<String> = vec![target.clone()];
    values.extend(from.iter().cloned());
    let migrated = tx
        .execute(
            &format!("UPDATE threads SET model_provider = ?1 WHERE model_provider IN ({})",
                (2..=from.len() + 1).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",")),
            params_from_iter(values.iter()),
        )
        .map_err(|e| e.to_string());
    let migrated = match migrated.and_then(|n| tx.commit().map(|_| n).map_err(|e| e.to_string())) {
        Ok(n) => n,
        Err(error) => {
            restore_rollout_first_lines(&originals);
            return Err(format!("更新 Codex 状态库失败: {error}；已还原改动过的会话文件"));
        }
    };
    log_info!(
        "[codex-threads] 已迁移 {} 个对话到 {}，改写 {} 个会话文件，备份: {}",
        migrated,
        target,
        originals.len(),
        backup_dir.display()
    );
    Ok((migrated, originals.len(), backup_dir))
}

fn restore_rollout_first_lines(originals: &serde_json::Map<String, Value>) {
    for (path, original) in originals {
        let Some(original) = original.as_str() else { continue };
        let path = Path::new(path);
        let restored = read_first_line(path)
            .and_then(|current| replace_first_line(path, current.len(), original.to_string()));
        if let Err(error) = restored {
            log_warn!("[codex-threads] 还原 {} 失败: {error}", path.display());
        }
    }
}

fn backup_stamp() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    millis.to_string()
}

// ── 桌面版进程控制 ────────────────────────────────────────────────

#[cfg(target_os = "macos")]
pub(crate) fn codex_desktop_running() -> bool {
    Command::new("osascript")
        .args(["-e", &format!("application id \"{CODEX_DESKTOP_BUNDLE_ID}\" is running")])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "true")
        .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn codex_desktop_running() -> bool {
    running_codex_desktop_process().is_some()
}

#[cfg(target_os = "macos")]
fn quit_codex_desktop() -> Result<(), String> {
    let _ = Command::new("osascript")
        .args(["-e", &format!("tell application id \"{CODEX_DESKTOP_BUNDLE_ID}\" to quit")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    for _ in 0..40 {
        if !codex_desktop_running() {
            // 给 Electron 子进程（内置 app-server）留出落盘时间
            std::thread::sleep(Duration::from_millis(800));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("ChatGPT 桌面版没有退出（可能有任务正在运行或弹出了确认框），请手动退出后重试".into())
}

#[cfg(target_os = "macos")]
fn open_codex_desktop() {
    let _ = Command::new("open")
        .args(["-b", CODEX_DESKTOP_BUNDLE_ID])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// 托盘切换没有前端参与：桌面版未运行时直接迁移；运行中时调出主窗口，由前端确认后迁移。
pub(crate) fn handle_codex_threads_after_tray_switch(app: &tauri::AppHandle) {
    match get_codex_thread_migration_plan() {
        Ok(Some(plan)) if !plan.desktop_running => {
            match migrate_codex_threads_at(&codex_config_dir()) {
                Ok((migrated, _, _)) => log_info!("[tray] 已自动迁移 {migrated} 个旧对话到 {}", plan.target_provider),
                Err(error) => log_warn!("[tray] 自动迁移旧对话失败: {error}"),
            }
            restart_codex_daemon_after_profile_switch();
        }
        Ok(Some(_)) => {
            crate::focus_main_window(app);
            let _ = app.emit("codex-thread-migration-needed", ());
        }
        Ok(None) => {}
        Err(error) => log_warn!("[tray] 读取旧对话迁移计划失败: {error}"),
    }
}

#[tauri::command]
pub(crate) fn get_codex_thread_migration_plan() -> Result<Option<CodexThreadMigrationPlan>, String> {
    codex_thread_migration_plan_at(&codex_config_dir(), codex_desktop_running())
}

/// 迁移其他登录方式下的对话。`restart_desktop` 为 true 时（仅 macOS）自动退出并重新打开桌面版。
#[tauri::command]
pub(crate) async fn migrate_codex_threads_to_current(
    restart_desktop: bool,
) -> Result<CodexThreadMigrationResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = codex_config_dir();
        let mut desktop_restarted = false;
        if codex_desktop_running() {
            #[cfg(target_os = "macos")]
            {
                if !restart_desktop {
                    return Err("请先退出 ChatGPT 桌面版再迁移".to_string());
                }
                quit_codex_desktop()?;
                desktop_restarted = true;
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = restart_desktop;
                return Err("请先完全退出 ChatGPT 桌面版（包括托盘图标）再迁移".to_string());
            }
        }
        let outcome = migrate_codex_threads_at(&dir);
        // 后台 app-server 缓存了对话元数据，迁移后重启它
        restart_codex_daemon_after_profile_switch();
        #[cfg(target_os = "macos")]
        if desktop_restarted {
            open_codex_desktop();
        }
        let (threads_migrated, files_rewritten, backup_dir) = outcome?;
        Ok(CodexThreadMigrationResult {
            target_provider: current_codex_provider(&dir),
            threads_migrated,
            files_rewritten,
            backup_dir: backup_dir.to_string_lossy().to_string(),
            desktop_restarted,
        })
    })
    .await
    .map_err(|e| format!("迁移任务异常退出: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempCodexDir(PathBuf);
    impl TempCodexDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("varswitch-threads-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(path.join("sessions/2026/12/12")).unwrap();
            Self(path)
        }
    }
    impl Drop for TempCodexDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ID_A: &str = "01a267eb-edc6-7130-aec1-bea2905212de";
    const ID_B: &str = "01a166a8-afa1-7732-8c45-9e2563b9ff08";
    const ID_C: &str = "01a26888-9620-7b50-be28-cf653ca0fc03";

    fn rollout(dir: &Path, name: &str, id: &str, provider: &str) -> PathBuf {
        let path = dir.join("sessions/2026/12/12").join(name);
        let meta = serde_json::json!({"type": "session_meta", "payload": {"id": id, "model_provider": provider}});
        fs::write(&path, format!("{}\n{{\"type\":\"event\",\"n\":1}}\n{{\"type\":\"event\",\"n\":2}}\n", meta)).unwrap();
        path
    }

    fn setup(provider: &str) -> TempCodexDir {
        let dir = TempCodexDir::new();
        fs::write(
            dir.0.join("config.toml"),
            format!("model_provider = \"{provider}\"\nmodel = \"m\"\n"),
        )
        .unwrap();
        let conn = Connection::open(dir.0.join("state_5.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, model_provider TEXT NOT NULL);",
        )
        .unwrap();
        for (id, p) in [(ID_A, "openai"), (ID_B, "custom"), (ID_C, "deepseek")] {
            conn.execute("INSERT INTO threads VALUES (?1, '', ?2)", [id, p]).unwrap();
        }
        // 旧库版本号更小，必须被忽略
        Connection::open(dir.0.join("state_4.sqlite")).unwrap();
        dir
    }

    fn provider_of(dir: &Path, id: &str) -> String {
        let conn = Connection::open(codex_state_db_path(dir).unwrap()).unwrap();
        conn.query_row("SELECT model_provider FROM threads WHERE id = ?1", [id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn parses_rollout_thread_ids() {
        assert_eq!(rollout_thread_id(&format!("rollout-2026-12-12T09-44-04-{ID_A}.jsonl")), Some(ID_A));
        assert_eq!(rollout_thread_id(&format!("rollout-2026-12-12T12-35-11-{ID_A}_{ID_C}.jsonl")), Some(ID_A));
        assert_eq!(rollout_thread_id("rollout-bad.jsonl"), None);
        assert_eq!(rollout_thread_id("notes.txt"), None);
    }

    #[test]
    fn plan_lists_other_providers_but_never_deepseek() {
        let dir = setup("custom");
        let plan = codex_thread_migration_plan_at(&dir.0, false).unwrap().unwrap();
        assert_eq!(plan.target_provider, "custom");
        assert_eq!(plan.from_providers, BTreeMap::from([("openai".into(), 1)]));
        assert_eq!(plan.thread_count, 1);

        let dir = setup("deepseek");
        assert_eq!(codex_thread_migration_plan_at(&dir.0, false).unwrap(), None);
    }

    #[test]
    fn api_mode_migrates_account_threads_and_their_rollouts() {
        let dir = setup("custom");
        let a1 = rollout(&dir.0, &format!("rollout-2026-12-12T09-44-04-{ID_A}.jsonl"), ID_A, "openai");
        let a2 = rollout(&dir.0, &format!("rollout-2026-12-12T12-35-11-{ID_A}_{ID_C}.jsonl"), ID_A, "openai");
        let b = rollout(&dir.0, &format!("rollout-2026-12-12T08-00-00-{ID_B}.jsonl"), ID_B, "custom");
        let b_before = fs::read_to_string(&b).unwrap();

        let (threads, files, backup) = migrate_codex_threads_at(&dir.0).unwrap();
        assert_eq!((threads, files), (1, 2));
        assert_eq!(provider_of(&dir.0, ID_A), "custom");
        assert_eq!(provider_of(&dir.0, ID_C), "deepseek");
        for file in [&a1, &a2] {
            let text = fs::read_to_string(file).unwrap();
            let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
            assert_eq!(first["payload"]["model_provider"], "custom");
            assert!(text.ends_with("{\"type\":\"event\",\"n\":2}\n"));
        }
        assert_eq!(fs::read_to_string(&b).unwrap(), b_before);
        assert!(backup.join("state_5.sqlite").exists());
        let manifest: Value = serde_json::from_str(&fs::read_to_string(backup.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["rollout_first_lines"].as_object().unwrap().len(), 2);

        // 再跑一次无事可做
        assert_eq!(migrate_codex_threads_at(&dir.0).unwrap().0, 0);
    }

    #[test]
    fn account_mode_migrates_api_threads_with_longer_provider_names() {
        let dir = setup("openai");
        let b = rollout(&dir.0, &format!("rollout-2026-12-12T08-00-00-{ID_B}.jsonl"), ID_B, "custom");
        // 切回更长的 provider 名称时需要整文件重写
        fs::write(dir.0.join("config.toml"), "model_provider = \"openai\"\n").unwrap();
        let (threads, files, _) = migrate_codex_threads_at(&dir.0).unwrap();
        assert_eq!((threads, files), (1, 1));
        assert_eq!(provider_of(&dir.0, ID_B), "openai");

        fs::write(dir.0.join("config.toml"), "model_provider = \"my-relay-provider\"\n").unwrap();
        let (threads, files, _) = migrate_codex_threads_at(&dir.0).unwrap();
        assert_eq!((threads, files), (2, 1));
        let text = fs::read_to_string(&b).unwrap();
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["payload"]["model_provider"], "my-relay-provider");
        assert_eq!(text.lines().count(), 3);
    }

    #[test]
    fn shorter_provider_rewrite_keeps_valid_json_line() {
        let dir = setup("custom");
        let path = rollout(&dir.0, &format!("rollout-2026-12-12T08-00-00-{ID_B}.jsonl"), ID_B, "my-relay-provider");
        let from = BTreeSet::from(["my-relay-provider".to_string()]);
        let original = rewrite_rollout_provider(&path, &from, "custom").unwrap().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let first = text.lines().next().unwrap();
        assert_eq!(first.len(), original.len());
        let parsed: Value = serde_json::from_str(first).unwrap();
        assert_eq!(parsed["payload"]["model_provider"], "custom");
        assert_eq!(text.lines().count(), 3);
    }

    /// 用 varswitch 真实生成的配置走一遍 API → 账号登录 → API，每一步对话都跟随当前方式。
    #[test]
    fn round_trip_between_api_and_account_login_keeps_threads_usable() {
        let dir = setup("custom");
        let a = rollout(&dir.0, &format!("rollout-2026-12-12T09-44-04-{ID_A}.jsonl"), ID_A, "openai");
        let b = rollout(&dir.0, &format!("rollout-2026-12-12T08-00-00-{ID_B}.jsonl"), ID_B, "custom");
        let first_provider = |path: &Path| -> String {
            let line = read_first_line(path).unwrap();
            serde_json::from_str::<Value>(line.trim_end()).unwrap()["payload"]["model_provider"]
                .as_str()
                .unwrap()
                .to_string()
        };

        // 1) 切到中转：旧的账号对话迁到 custom，openai 也被导向中转
        let api = codex_config_toml_content("custom", "gpt-6.3-astra", "https://relay.test/v1", "k", false);
        fs::write(dir.0.join("config.toml"), &api).unwrap();
        assert_eq!(migrate_codex_threads_at(&dir.0).unwrap().0, 1);
        assert_eq!((first_provider(&a), first_provider(&b)), ("custom".into(), "custom".into()));

        // 2) 切到账号登录：全部 API 对话迁到 openai，中转专用键被清掉
        let account = codex_account_login_config(&api).unwrap();
        assert!(!account.contains("openai_base_url") && !account.contains("model_catalog_json"));
        fs::write(dir.0.join("config.toml"), &account).unwrap();
        assert_eq!(migrate_codex_threads_at(&dir.0).unwrap().0, 2);
        assert_eq!((provider_of(&dir.0, ID_A), provider_of(&dir.0, ID_B)), ("openai".into(), "openai".into()));
        assert_eq!((first_provider(&a), first_provider(&b)), ("openai".into(), "openai".into()));

        // 3) 再切回中转：全部回到 custom；DeepSeek 对话始终不动
        let back = merge_codex_config_with_preserved_sections(&api, &account);
        fs::write(dir.0.join("config.toml"), &back).unwrap();
        assert_eq!(toml_line_value(&back, "model_provider"), "custom");
        assert_eq!(migrate_codex_threads_at(&dir.0).unwrap().0, 2);
        assert_eq!((first_provider(&a), first_provider(&b)), ("custom".into(), "custom".into()));
        assert_eq!(provider_of(&dir.0, ID_C), "deepseek");
        assert_eq!(codex_thread_migration_plan_at(&dir.0, false).unwrap(), None);
    }

    /// 在真实数据副本上演练：VARSWITCH_TEST_CODEX_DIR=<副本目录> cargo test -- --ignored real_data
    #[test]
    #[ignore]
    fn real_data_rehearsal() {
        let dir = PathBuf::from(std::env::var("VARSWITCH_TEST_CODEX_DIR").expect("需要副本目录"));
        let plan = codex_thread_migration_plan_at(&dir, false).unwrap();
        println!("plan: {plan:?}");
        let started = std::time::Instant::now();
        let (threads, files, backup) = migrate_codex_threads_at(&dir).unwrap();
        println!("migrated {threads} threads, rewrote {files} files in {:?}, backup {}", started.elapsed(), backup.display());
        assert_eq!(threads, plan.map(|p| p.thread_count).unwrap_or(0));
        assert_eq!(codex_thread_migration_plan_at(&dir, false).unwrap(), None);
    }

    #[test]
    fn missing_state_db_means_nothing_to_migrate() {
        let dir = TempCodexDir::new();
        assert_eq!(codex_thread_migration_plan_at(&dir.0, true).unwrap(), None);
    }
}
