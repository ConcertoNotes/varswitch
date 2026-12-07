//! Unix 环境变量持久化。直接编辑启动文件，不执行用户的 shell 配置。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MARKER: &str = " # VarSwitch-managed";
const CLAUDE_LOGIN_MARKER: &str = " # VarSwitch-account-login";
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq)]
enum Syntax {
    Posix,
    Fish,
}

fn targets(
    home: &Path,
    shell: &Path,
    zdotdir: Option<PathBuf>,
    xdg: Option<PathBuf>,
) -> Result<Vec<(PathBuf, Syntax)>, String> {
    let paths = match shell.file_name().and_then(|s| s.to_str()).unwrap_or("zsh") {
        "zsh" => vec![(
            zdotdir.unwrap_or_else(|| home.to_path_buf()).join(".zshrc"),
            Syntax::Posix,
        )],
        "bash" => {
            // macOS Terminal 默认启动 login shell；Linux 终端通常读取 .bashrc。
            let login = [".bash_profile", ".bash_login", ".profile"]
                .into_iter()
                .map(|name| home.join(name))
                .find(|p| p.exists())
                .unwrap_or_else(|| home.join(".bash_profile"));
            vec![
                (home.join(".bashrc"), Syntax::Posix),
                (login, Syntax::Posix),
            ]
        }
        "fish" => vec![(
            xdg.unwrap_or_else(|| home.join(".config"))
                .join("fish/config.fish"),
            Syntax::Fish,
        )],
        "sh" | "dash" | "ksh" => vec![(home.join(".profile"), Syntax::Posix)],
        other => {
            return Err(format!(
                "暂不支持 {other} 的环境变量持久化，请使用 zsh、bash 或 fish"
            ))
        }
    };
    Ok(paths)
}

fn current_targets() -> Result<Vec<(PathBuf, Syntax)>, String> {
    let nonempty = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = nonempty("HOME").ok_or("无法获取 HOME 目录")?;
    let shell = nonempty("SHELL").unwrap_or_else(|| {
        PathBuf::from(if cfg!(target_os = "macos") {
            "/bin/zsh"
        } else {
            "/bin/sh"
        })
    });
    targets(
        &home,
        &shell,
        nonempty("ZDOTDIR"),
        nonempty("XDG_CONFIG_HOME"),
    )
}

fn validate(name: &str, value: Option<&str>) -> Result<(), String> {
    let mut chars = name.chars();
    if !chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        || !chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
    {
        return Err("非法的环境变量名".into());
    }
    if value.is_some_and(|v| v.contains(['\0', '\n', '\r'])) {
        return Err(format!("环境变量 {name} 不能包含换行或 NUL"));
    }
    Ok(())
}

fn quote(value: &str, syntax: Syntax) -> String {
    match syntax {
        Syntax::Posix => format!("'{}'", value.replace('\'', "'\\''")),
        Syntax::Fish => format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

// Some(None) 表示显式 unset，不能再回退到应用启动时继承的旧值。
fn managed_value(line: &str, name: &str, syntax: Syntax) -> Option<Option<String>> {
    let line = line.trim();
    let body = line.strip_suffix(MARKER).or_else(|| {
        line.strip_suffix(CLAUDE_LOGIN_MARKER)
            .filter(|body| *body == unset_command(name, syntax))
    })?;
    if body == format!("unset {name}") || body == format!("set -e {name}") {
        return Some(None);
    }
    let prefix = match syntax {
        Syntax::Posix => format!("export {name}="),
        Syntax::Fish => format!("set -gx {name} "),
    };
    let raw = body.strip_prefix(&prefix)?;
    let value = if let Some(single) = raw.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        match syntax {
            Syntax::Posix => single.replace("'\\''", "'"),
            Syntax::Fish => {
                let mut out = String::new();
                let mut chars = single.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        out.push(chars.next()?);
                    } else {
                        out.push(c);
                    }
                }
                out
            }
        }
    } else {
        // 兼容旧版本 export NAME="value" 的持久化格式。
        raw.strip_prefix('"')?.strip_suffix('"')?.to_string()
    };
    Some(Some(value))
}

fn unset_command(name: &str, syntax: Syntax) -> String {
    match syntax {
        Syntax::Posix => format!("unset {name}"),
        Syntax::Fish => format!("set -e {name}"),
    }
}

fn rewrite(content: &str, name: &str, value: Option<&str>, syntax: Syntax) -> String {
    let mut output = String::new();
    let account_guard = format!("{}{CLAUDE_LOGIN_MARKER}", unset_command(name, syntax));
    let mut has_account_guard = false;
    for line in content.lines() {
        if line.trim() == account_guard {
            // A failed API profile switch restores this guard along with its paused exports.
            has_account_guard = true;
            output.push_str(line);
            output.push('\n');
        } else if managed_value(line, name, syntax).is_none() {
            output.push_str(line);
            output.push('\n');
        }
    }
    if value.is_none() && has_account_guard {
        return output;
    }
    let command = match (syntax, value) {
        (Syntax::Posix, Some(v)) => format!("export {name}={}", quote(v, syntax)),
        (Syntax::Fish, Some(v)) => format!("set -gx {name} {}", quote(v, syntax)),
        (_, None) => unset_command(name, syntax),
    };
    output.push_str(&format!("{command}{MARKER}\n"));
    output
}

// Match a standalone POSIX assignment without sourcing the startup file. The value
// may be quoted, but a continuation or a second command stays outside the edit.
fn export_word<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.trim_start().strip_prefix("export")?;
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let word = rest.trim_start().strip_prefix(name)?.strip_prefix('=')?;
    let mut quoted = None;
    let mut escaped = false;
    for (index, ch) in word.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && quoted != Some('\'') {
            escaped = true;
        } else if let Some(quote) = quoted {
            if ch == quote {
                quoted = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quoted = Some(ch);
        } else if ch.is_whitespace() {
            let trailing = word[index..].trim_start();
            return (trailing.is_empty() || trailing.starts_with('#')).then_some(&word[..index]);
        } else if matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '`') {
            return None;
        }
    }
    (quoted.is_none() && !escaped).then_some(word)
}

fn is_export(line: &str, name: &str, syntax: Syntax) -> bool {
    matches!(managed_value(line, name, syntax), Some(Some(_)))
        || (syntax == Syntax::Posix && export_word(line, name).is_some())
}

fn paused_export<'a>(line: &'a str, name: &str, syntax: Syntax) -> Option<&'a str> {
    line.strip_prefix("# ")?
        .strip_suffix(CLAUDE_LOGIN_MARKER)
        .filter(|original| is_export(original, name, syntax))
}

fn rewrite_claude_export(
    content: &str,
    name: &str,
    syntax: Syntax,
    account_login: bool,
    resume_manual: bool,
) -> String {
    let guard = format!("{}{CLAUDE_LOGIN_MARKER}", unset_command(name, syntax));
    let has_active_export = content.lines().any(|line| is_export(line, name, syntax));
    let has_own_export = has_active_export
        || content
            .lines()
            .any(|line| paused_export(line, name, syntax).is_some());
    // A manually paused file has no VarSwitch marker. Use its last matching export.
    let manual_line = (resume_manual && !has_own_export)
        .then(|| {
            content
                .lines()
                .enumerate()
                .filter(|(_, line)| {
                    line.trim_start()
                        .strip_prefix('#')
                        .is_some_and(|body| is_export(body, name, syntax))
                })
                .last()
                .map(|(index, _)| index)
        })
        .flatten();
    let mut output = String::new();
    for (index, raw) in content.split_inclusive('\n').enumerate() {
        let line = raw.trim_end_matches(['\r', '\n']);
        let ending = &raw[line.len()..];
        if line.trim() == guard {
            continue;
        }
        let manual_export =
            (manual_line == Some(index)).then(|| line.trim_start()[1..].trim_start());
        if account_login {
            if let Some(original) = paused_export(line, name, syntax) {
                // Retire exports from before a different API profile was selected.
                if has_active_export {
                    if managed_value(original, name, syntax).is_some() {
                        continue;
                    }
                    output.push_str("# ");
                    output.push_str(original);
                } else {
                    output.push_str(line);
                }
            } else if is_export(line, name, syntax) || manual_export.is_some() {
                output.push_str("# ");
                output.push_str(manual_export.unwrap_or(line));
                output.push_str(CLAUDE_LOGIN_MARKER);
            } else {
                output.push_str(line);
            }
        } else {
            let restored = paused_export(line, name, syntax).or(manual_export);
            output.push_str(restored.unwrap_or(line));
        }
        output.push_str(ending);
    }
    if account_login {
        append_line(&mut output, &guard);
    }
    output
}

fn append_line(content: &mut String, line: &str) {
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    if !content.is_empty() && !content.ends_with('\n') {
        content.push_str(newline);
    }
    content.push_str(line);
    content.push_str(newline);
}

fn literal_export(line: &str, name: &str, syntax: Syntax) -> Option<Option<String>> {
    if let Some(value) = managed_value(line, name, syntax) {
        return Some(value);
    }
    let word = (syntax == Syntax::Posix)
        .then(|| export_word(line, name))
        .flatten()?;
    if let Some(value) = word.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        if !value.contains('\'') {
            return Some(Some(value.to_string()));
        }
    }
    let value = word
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(word);
    (!value.contains(['$', '`', '\\', '\'', '"', '~'])).then(|| Some(value.to_string()))
}

pub(crate) fn get(name: &str) -> Option<String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(paths) = current_targets() {
        // bash login 文件在 .bashrc 之后写入；按最终生效顺序读取。
        for (path, syntax) in paths.iter().rev() {
            if let Ok(content) = fs::read_to_string(path) {
                if let Some(value) = content
                    .lines()
                    .rev()
                    .find_map(|line| literal_export(line, name, *syntax))
                {
                    return value;
                }
            }
        }
    }
    std::env::var(name).ok()
}

type ShellFile = (PathBuf, Syntax, Option<String>);

fn read_targets(paths: &[(PathBuf, Syntax)]) -> Result<Vec<ShellFile>, String> {
    let mut originals = Vec::new();
    for (path, syntax) in paths {
        // 保留用户通过 dotfiles 管理的符号链接，替换真实目标文件。
        let path = if path.is_symlink() {
            path.canonicalize()
                .map_err(|e| format!("解析 Shell 配置链接失败: {e}"))?
        } else {
            path.clone()
        };
        let content = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取 Shell 配置 {} 失败: {e}", path.display())),
        };
        originals.push((path, *syntax, content));
    }
    Ok(originals)
}

fn persist_contents(
    originals: &[ShellFile],
    updated: Vec<String>,
    publish: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut written = Vec::new();
    let result = (|| {
        for ((path, _, original), content) in originals.iter().zip(updated) {
            if original.as_deref().unwrap_or_default() == content {
                continue;
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            crate::write_file_atomic(path, &content)?;
            written.push((path, original));
        }
        publish()
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for (path, content) in written.into_iter().rev() {
            let restored = match content {
                Some(text) => crate::write_file_atomic(path, text),
                None if path.exists() => fs::remove_file(path).map_err(|e| e.to_string()),
                None => Ok(()),
            };
            if let Err(e) = restored {
                failures.push(e);
            }
        }
        return Err(if failures.is_empty() {
            error
        } else {
            format!("{error}；恢复 Shell 配置失败: {}", failures.join("; "))
        });
    }
    Ok(())
}

fn persist(
    paths: &[(PathBuf, Syntax)],
    name: &str,
    value: Option<&str>,
    publish: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    validate(name, value)?;
    let originals = read_targets(paths)?;
    let updated = originals
        .iter()
        .map(|(_, syntax, original)| {
            rewrite(
                original.as_deref().unwrap_or_default(),
                name,
                value,
                *syntax,
            )
        })
        .collect();
    persist_contents(&originals, updated, publish)
}

#[cfg(target_os = "macos")]
fn publish_env(name: &str, value: Option<&str>) -> Result<(), String> {
    // Finder / Dock 启动的应用不读取 .zshrc；更新用户 launchd 环境供后续 GUI 进程继承。
    let mut command = std::process::Command::new("/bin/launchctl");
    command
        .arg(if value.is_some() {
            "setenv"
        } else {
            "unsetenv"
        })
        .arg(name);
    if let Some(value) = value {
        command.arg(value);
    }
    let output = command
        .output()
        .map_err(|e| format!("更新 macOS 用户环境失败: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "更新 macOS 用户环境变量 {name} 失败（{}）",
            output.status
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn publish_env(_name: &str, _value: Option<&str>) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn published_env(name: &str) -> Result<Option<String>, String> {
    let output = std::process::Command::new("/bin/launchctl")
        .args(["getenv", name])
        .output()
        .map_err(|e| format!("读取 macOS 用户环境失败: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "读取 macOS 用户环境变量 {name} 失败（{}）",
            output.status
        ));
    }
    if output.stdout.is_empty() {
        return Ok(None);
    }
    let value =
        String::from_utf8(output.stdout).map_err(|_| format!("{name} 不是有效的 UTF-8 值"))?;
    Ok(Some(value.strip_suffix('\n').unwrap_or(&value).to_owned()))
}

#[cfg(not(target_os = "macos"))]
fn published_env(_name: &str) -> Result<Option<String>, String> {
    Ok(None)
}

pub(crate) fn has_published_values(names: &[&str]) -> bool {
    names.iter().any(|name| {
        published_env(name).map_or(true, |value| {
            value.is_some_and(|value| !value.trim().is_empty())
        })
    })
}

fn set_process_env(name: &str, value: Option<&str>) {
    match value {
        Some(value) => std::env::set_var(name, value),
        None => std::env::remove_var(name),
    }
}

pub(crate) fn set(name: &str, value: Option<&str>) -> Result<(), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    persist(&current_targets()?, name, value, || {
        publish_env(name, value)
    })?;
    set_process_env(name, value);
    Ok(())
}

pub(crate) fn switch_claude_exports(
    values: &[(&str, Option<&str>)],
    account_login: bool,
    resume_manual: bool,
    commit: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let originals = read_targets(&current_targets()?)?;
    let mut updated: Vec<String> = originals
        .iter()
        .map(|(_, _, content)| content.clone().unwrap_or_default())
        .collect();
    let mut changes = Vec::new();
    for &(name, fallback) in values {
        validate(name, if account_login { None } else { fallback })?;
        let previous = published_env(name)?;
        for ((_, syntax, _), content) in originals.iter().zip(&mut updated) {
            *content = rewrite_claude_export(
                content,
                name,
                *syntax,
                account_login,
                resume_manual && fallback.is_some(),
            );
        }
        let next = if account_login {
            if let Some(value) = previous
                .as_deref()
                .map(str::to_owned)
                .or_else(|| std::env::var(name).ok())
            {
                let paused = originals
                    .iter()
                    .zip(&updated)
                    .any(|((_, syntax, _), content)| {
                        content
                            .lines()
                            .any(|line| paused_export(line, name, *syntax).is_some())
                    });
                if !paused {
                    validate(name, Some(&value))?;
                    if let Some(((_, syntax, _), content)) =
                        originals.last().zip(updated.last_mut())
                    {
                        let export = rewrite("", name, Some(&value), *syntax);
                        append_line(
                            content,
                            &format!("# {}{CLAUDE_LOGIN_MARKER}", export.trim_end()),
                        );
                    }
                }
            }
            None
        } else {
            let has_export = originals
                .iter()
                .zip(&updated)
                .any(|((_, syntax, _), content)| {
                    content.lines().any(|line| is_export(line, name, *syntax))
                });
            if let Some(value) = fallback.filter(|_| !has_export) {
                for ((_, syntax, _), content) in originals.iter().zip(&mut updated) {
                    *content = rewrite(content, name, Some(value), *syntax);
                }
            }
            originals
                .iter()
                .zip(&updated)
                .rev()
                .find_map(|((_, syntax, _), content)| {
                    content
                        .lines()
                        .rev()
                        .find_map(|line| literal_export(line, name, *syntax))
                })
                .unwrap_or_else(|| fallback.map(str::to_owned))
        };
        changes.push((name, previous, next));
    }
    persist_contents(&originals, updated, || {
        let mut published = 0;
        let result = (|| {
            for (name, _, value) in &changes {
                publish_env(name, value.as_deref())?;
                published += 1;
            }
            commit()
        })();
        if let Err(error) = result {
            let failures: Vec<_> = changes[..published]
                .iter()
                .rev()
                .filter_map(|(name, previous, _)| publish_env(name, previous.as_deref()).err())
                .collect();
            return if failures.is_empty() {
                Err(error)
            } else {
                Err(format!(
                    "{error}；恢复用户环境失败: {}",
                    failures.join("; ")
                ))
            };
        }
        for (name, _, next) in &changes {
            set_process_env(name, next.as_deref());
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn temp_dir() -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "varswitch-shell-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn values_survive_real_shells_without_expansion_or_command_execution() {
        let dir = temp_dir();
        let sentinel = dir.join("must-not-exist");
        let value = format!(
            "key'\"$HOME`touch {0}`$(touch {0})\\tail # 中文",
            sentinel.display()
        );
        for shell in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
            if !Path::new(shell).exists() {
                continue;
            }
            let script = format!(
                "{}printf '%s' \"$VS_TEST\"",
                rewrite("", "VS_TEST", Some(&value), Syntax::Posix)
            );
            let output = Command::new(shell)
                .args(["-f", "-c", &script])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap(), value);
        }
        assert!(!sentinel.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacement_migrates_legacy_lines_preserves_user_content_and_unsets_stale_values() {
        let original = "# user settings\nexport KEEP=ok\nexport KEY=\"old\" # VarSwitch-managed\nexport KEY=\"duplicate\" # VarSwitch-managed\n";
        let updated = rewrite(original, "KEY", Some("new'value"), Syntax::Posix);
        assert_eq!(updated.matches(MARKER).count(), 1);
        assert!(updated.starts_with("# user settings\nexport KEEP=ok\n"));
        assert_eq!(
            updated
                .lines()
                .find_map(|l| managed_value(l, "KEY", Syntax::Posix)),
            Some(Some("new'value".into()))
        );
        assert_eq!(
            rewrite(&updated, "KEY", Some("new'value"), Syntax::Posix),
            updated
        );
        let removed = rewrite(&updated, "KEY", None, Syntax::Posix);
        assert_eq!(
            removed
                .lines()
                .find_map(|l| managed_value(l, "KEY", Syntax::Posix)),
            Some(None)
        );
        let output = Command::new("/bin/sh")
            .args(["-c", &format!("{removed}printf '%s' \"${{KEY-unset}}\"")])
            .env("KEY", "stale")
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"unset");
    }

    #[test]
    fn claude_login_disables_real_zsh_exports_and_restores_the_same_lines() {
        let original = concat!(
            "# export ANTHROPIC_AUTH_TOKEN='example'\n",
            "export KEEP=ok\n",
            "export ANTHROPIC_AUTH_TOKEN=\"test-token\" # gateway\n",
            "export ANTHROPIC_BASE_URL='https://gateway.example' # VarSwitch-managed\n",
        );
        let names = ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"];
        let mut paused = original.to_string();
        for name in names {
            paused = rewrite_claude_export(&paused, name, Syntax::Posix, true, false);
            assert!(paused.contains(&format!("# export {name}=")));
        }
        let run_zsh = |content: &str| {
            let script = format!("{content}printf '%s|%s|%s' \"${{ANTHROPIC_AUTH_TOKEN-unset}}\" \"${{ANTHROPIC_BASE_URL-unset}}\" \"$KEEP\"");
            let output = Command::new("/bin/zsh")
                .args(["-f", "-c", &script])
                .env("ANTHROPIC_AUTH_TOKEN", "inherited")
                .env("ANTHROPIC_BASE_URL", "https://stale.example")
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        if Path::new("/bin/zsh").exists() {
            assert_eq!(run_zsh(&paused), "unset|unset|ok");
        }

        // Simulate selecting an API profile and rolling back after a later write failed.
        let new_api = rewrite(&paused, names[0], Some("new-api"), Syntax::Posix);
        paused = rewrite(&new_api, names[0], None, Syntax::Posix);
        for name in names {
            paused = rewrite_claude_export(&paused, name, Syntax::Posix, false, false);
        }
        assert_eq!(paused, original);
        if Path::new("/bin/zsh").exists() {
            assert_eq!(run_zsh(&paused), "test-token|https://gateway.example|ok");
        }
    }

    #[test]
    fn claude_login_restores_a_manually_commented_export_by_name() {
        let original = "# export KEY='example'\r\nexport KEEP='ok'\r\n#export KEY='active'\r\n";
        let restored = rewrite_claude_export(original, "KEY", Syntax::Posix, false, true);
        assert_eq!(
            restored,
            "# export KEY='example'\r\nexport KEEP='ok'\r\nexport KEY='active'\r\n"
        );
    }

    #[test]
    fn repairing_account_login_keeps_the_paused_export_for_switching_back() {
        for original in [
            "export ANTHROPIC_AUTH_TOKEN='example-token'\n",
            "export ANTHROPIC_AUTH_TOKEN='example-token' # VarSwitch-managed\n",
        ] {
            let paused =
                rewrite_claude_export(original, "ANTHROPIC_AUTH_TOKEN", Syntax::Posix, true, false);
            let repaired =
                rewrite_claude_export(&paused, "ANTHROPIC_AUTH_TOKEN", Syntax::Posix, true, false);
            assert_eq!(repaired, paused);
            assert_eq!(
                rewrite_claude_export(
                    &repaired,
                    "ANTHROPIC_AUTH_TOKEN",
                    Syntax::Posix,
                    false,
                    false
                ),
                original,
            );

            let manually_paused = format!("#{original}");
            let repaired = rewrite_claude_export(
                &manually_paused,
                "ANTHROPIC_AUTH_TOKEN",
                Syntax::Posix,
                true,
                true,
            );
            assert_eq!(repaired, paused);
        }
    }

    #[test]
    fn shell_paths_honor_login_files_zdotdir_and_fish_config() {
        let home = temp_dir();
        let custom = home.join("custom");
        assert_eq!(
            targets(&home, Path::new("/bin/zsh"), Some(custom.clone()), None).unwrap()[0].0,
            custom.join(".zshrc")
        );
        fs::write(home.join(".profile"), "# existing login file").unwrap();
        let bash = targets(&home, Path::new("/bin/bash"), None, None).unwrap();
        assert_eq!(bash[0].0, home.join(".bashrc"));
        assert_eq!(bash[1].0, home.join(".profile"));
        assert_eq!(
            targets(
                &home,
                Path::new("/usr/local/bin/fish"),
                None,
                Some(custom.clone())
            )
            .unwrap()[0],
            (custom.join("fish/config.fish"), Syntax::Fish)
        );
        assert!(targets(&home, Path::new("/bin/tcsh"), None, None).is_err());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn publish_failure_rolls_back_files_and_success_preserves_symlinks() {
        let dir = temp_dir();
        let real = dir.join("real-rc");
        let link = dir.join(".zshrc");
        fs::write(&real, "# keep me\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let new = dir.join("new-rc");
        let paths = vec![(link.clone(), Syntax::Posix), (new.clone(), Syntax::Posix)];
        assert!(persist(&paths, "KEY", Some("value"), || Err(
            "launchd unavailable".into()
        ))
        .is_err());
        assert_eq!(fs::read_to_string(&real).unwrap(), "# keep me\n");
        assert!(!new.exists());
        persist(&paths, "KEY", Some("value"), || Ok(())).unwrap();
        assert!(link.is_symlink());
        assert!(fs::read_to_string(&real)
            .unwrap()
            .contains("export KEY='value'"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fish_quoting_round_trips_and_invalid_input_does_not_touch_files() {
        let value = "key'\\$()\"#中文";
        let line = rewrite("", "KEY", Some(value), Syntax::Fish);
        assert_eq!(
            managed_value(line.trim(), "KEY", Syntax::Fish),
            Some(Some(value.into()))
        );
        let dir = temp_dir();
        let path = dir.join(".zshrc");
        for (name, value) in [
            ("BAD;NAME", "ok"),
            ("KEY", "line\nbreak"),
            ("KEY", "nul\0byte"),
        ] {
            assert!(
                persist(&[(path.clone(), Syntax::Posix)], name, Some(value), || Ok(
                    ()
                ))
                .is_err()
            );
            assert!(!path.exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
