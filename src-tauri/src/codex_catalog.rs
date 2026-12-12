//! 中转站 Codex 模型目录修补。
//!
//! 中转（如 Sub2API）对自己没有模板的新模型，会在 Codex 格式目录
//! （`{base_url}/models?client_version=...`）里返回占位条目：推理档位只有 `none`，
//! 导致 Codex 不显示推理强度、也拿不到正确的提示词和工具元数据。
//! 这里拉取当前中转的目录，用同系列（astra/sol/luna/terra…）最新的真实条目补齐占位条目，
//! 写到 `~/.codex/model-catalog-override.json`，再在 config.toml 中引用它。
//! 拉取失败时不引用覆盖目录，让 Codex 回退到自己拉取，绝不留下过期目录。

use crate::*;
use serde_json::Value;

pub(crate) const CODEX_RELAY_MODEL_CATALOG_FILE: &str = "model-catalog-override.json";
/// 记住见过的每个真实条目，供后续占位条目做模板（与本机同步脚本共用同一格式）。
pub(crate) const CODEX_MODEL_TEMPLATES_FILE: &str = "model-templates.json";
const FALLBACK_CLIENT_VERSION: &str = "0.177.0";

fn efforts(model: &Value) -> Vec<String> {
    model
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter_map(|level| level.get("effort").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 中转生成的占位条目：没有推理档位，或只有 `none`。
pub(crate) fn is_placeholder_model(model: &Value) -> bool {
    let efforts = efforts(model);
    efforts.is_empty() || efforts == ["none"]
}

/// `gpt-6.3-astra` -> (Some("astra"), [6, 3])；`gpt-6-sol` -> (Some("sol"), [6])。
fn model_family(slug: &str) -> (Option<String>, Vec<u32>) {
    let Some(rest) = slug.strip_prefix("gpt-") else {
        return (None, Vec::new());
    };
    let (version, family) = match rest.split_once('-') {
        Some((version, family)) => (version, Some(family)),
        None => (rest, None),
    };
    let parsed: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    match parsed {
        Some(numbers) if !numbers.is_empty() => (
            family
                .filter(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_lowercase()))
                .map(str::to_string),
            numbers,
        ),
        _ => (None, Vec::new()),
    }
}

fn pretty_model_name(slug: &str) -> String {
    let (family, version) = model_family(slug);
    if version.is_empty() {
        return slug.to_string();
    }
    let version = version.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
    match family {
        Some(family) => {
            let mut chars = family.chars();
            let capitalized = chars
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default();
            format!("GPT-{version}-{capitalized}")
        }
        None => format!("GPT-{version}"),
    }
}

fn slug_of(model: &Value) -> &str {
    model.get("slug").and_then(Value::as_str).unwrap_or_default()
}

/// 用模板库补齐占位条目，返回 `新模型 <- 模板` 列表。模板库会吸收本次目录里的真实条目。
pub(crate) fn patch_placeholder_models(
    models: &mut [Value],
    templates: &mut serde_json::Map<String, Value>,
) -> Vec<String> {
    for model in models.iter() {
        if !is_placeholder_model(model) && !slug_of(model).is_empty() {
            templates.insert(slug_of(model).to_string(), model.clone());
        }
    }
    let top_priority = models
        .iter()
        .filter(|model| !is_placeholder_model(model))
        .filter_map(|model| model.get("priority").and_then(Value::as_i64))
        .min()
        .unwrap_or(1);

    let mut patched = Vec::new();
    for model in models.iter_mut() {
        if !is_placeholder_model(model) {
            continue;
        }
        let slug = slug_of(model).to_string();
        let (Some(family), _) = model_family(&slug) else {
            continue;
        };
        let template = templates
            .values()
            .filter(|t| slug_of(t) != slug && model_family(slug_of(t)).0.as_deref() == Some(family.as_str()))
            .max_by(|a, b| model_family(slug_of(a)).1.cmp(&model_family(slug_of(b)).1));
        let Some(template) = template else {
            continue;
        };
        let template_slug = slug_of(template).to_string();
        let mut replacement = template.clone();
        if let Some(object) = replacement.as_object_mut() {
            object.insert("slug".into(), Value::String(slug.clone()));
            object.insert("display_name".into(), Value::String(pretty_model_name(&slug)));
            object.insert("priority".into(), Value::from(top_priority - 1));
        }
        *model = replacement;
        patched.push(format!("{slug} <- {template_slug}"));
    }
    patched
}

/// Codex 上次拉目录时用的版本号；读不到时用保守的默认值。
fn codex_client_version(dir: &Path) -> String {
    fs::read_to_string(dir.join("models_cache.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|cache| cache.get("client_version").and_then(Value::as_str).map(str::to_string))
        .filter(|version| !version.trim().is_empty())
        .unwrap_or_else(|| FALLBACK_CLIENT_VERSION.to_string())
}

fn fetch_relay_catalog(base_url: &str, api_key: &str, client_version: &str) -> Result<Vec<Value>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let response = client
        .get(url)
        .query(&[("client_version", client_version)])
        .bearer_auth(api_key)
        .send()
        .map_err(|e| format!("请求模型目录失败: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("模型目录返回 HTTP {status}"));
    }
    let body: Value = response.json().map_err(|e| format!("模型目录不是 JSON: {e}"))?;
    match body.get("models").and_then(Value::as_array) {
        Some(models) if !models.is_empty() => Ok(models.clone()),
        _ => Err("该中转未提供 Codex 格式的模型目录".into()),
    }
}

/// 拉取并修补目录，写入覆盖目录文件，返回文件路径和修补列表。失败时不改动任何文件。
pub(crate) fn sync_relay_model_catalog_at(
    dir: &Path,
    base_url: &str,
    api_key: &str,
) -> Result<(PathBuf, Vec<String>), String> {
    let mut models = fetch_relay_catalog(base_url, api_key, &codex_client_version(dir))?;
    let templates_path = dir.join(CODEX_MODEL_TEMPLATES_FILE);
    let mut templates = fs::read_to_string(&templates_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let patched = patch_placeholder_models(&mut models, &mut templates);

    let catalog_path = dir.join(CODEX_RELAY_MODEL_CATALOG_FILE);
    let catalog = serde_json::to_string(&serde_json::json!({ "models": models })).map_err(|e| e.to_string())?;
    write_file_atomic(&catalog_path, &catalog).map_err(|e| format!("写入模型目录失败: {e}"))?;
    let templates = serde_json::to_string(&Value::Object(templates)).map_err(|e| e.to_string())?;
    if let Err(error) = write_file_atomic(&templates_path, &templates) {
        log_warn!("[codex-catalog] 保存模型模板库失败: {error}");
    }
    Ok((catalog_path, patched))
}

/// 在根配置中设置 / 移除 `model_catalog_json`（放在 `model = ...` 之后）。
pub(crate) fn set_root_model_catalog_json(config: &str, catalog_path: Option<&Path>) -> String {
    let newline = if config.contains("\r\n") { "\r\n" } else { "\n" };
    let mut in_root = true;
    let mut lines = Vec::new();
    let mut inserted = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if is_toml_section_header(trimmed) {
            if in_root && !inserted {
                if let Some(path) = catalog_path {
                    lines.push(catalog_line(path));
                    inserted = true;
                }
            }
            in_root = false;
        }
        if in_root && toml_root_key(line).as_deref() == Some("model_catalog_json") {
            continue;
        }
        lines.push(line.to_string());
        if in_root && !inserted && toml_root_key(line).as_deref() == Some("model") {
            if let Some(path) = catalog_path {
                lines.push(catalog_line(path));
                inserted = true;
            }
        }
    }
    if !inserted {
        if let Some(path) = catalog_path {
            lines.push(catalog_line(path));
        }
    }
    let mut output = lines.join(newline);
    output.push_str(newline);
    output
}

fn catalog_line(path: &Path) -> String {
    format!(
        "model_catalog_json = \"{}\"",
        escape_toml_string_value(&path.to_string_lossy())
    )
}

/// 切换完成后在后台调用：只在 config.toml 仍指向同一中转时才写入引用，避免与后续切换竞争。
pub(crate) fn apply_relay_model_catalog_at(dir: &Path, base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let config_path = dir.join("config.toml");
    let synced = sync_relay_model_catalog_at(dir, base_url, api_key);
    let config = fs::read_to_string(&config_path).map_err(|e| format!("读取 config.toml 失败: {e}"))?;
    let provider = toml_line_value(&config, "model_provider");
    let current_base = toml_section_value(&config, &format!("model_providers.{}", provider.trim()), "base_url");
    if current_base.trim_end_matches('/') != base_url.trim_end_matches('/') {
        return Err("配置已切换到其他中转，跳过本次模型目录写入".into());
    }
    let (updated, result) = match synced {
        Ok((path, patched)) => (set_root_model_catalog_json(&config, Some(&path)), Ok(patched)),
        Err(error) => (set_root_model_catalog_json(&config, None), Err(error)),
    };
    if updated != config {
        write_file_atomic(&config_path, &updated).map_err(|e| format!("写入 config.toml 失败: {e}"))?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn real(slug: &str, priority: i64) -> Value {
        json!({
            "slug": slug,
            "display_name": slug,
            "priority": priority,
            "description": "real",
            "default_reasoning_level": "low",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "high"}, {"effort": "ultra"}
            ]
        })
    }

    fn placeholder(slug: &str) -> Value {
        json!({
            "slug": slug,
            "display_name": slug,
            "priority": 50,
            "description": "OpenAI GPT coding model routed through Sub2API.",
            "default_reasoning_level": "none",
            "supported_reasoning_levels": [{"effort": "none"}]
        })
    }

    #[test]
    fn parses_model_families() {
        assert_eq!(model_family("gpt-6.3-astra"), (Some("astra".into()), vec![6, 3]));
        assert_eq!(model_family("gpt-6-sol"), (Some("sol".into()), vec![6]));
        assert_eq!(model_family("gpt-reserve"), (None, vec![]));
        assert_eq!(pretty_model_name("gpt-6.3-astra"), "GPT-6.3-Astra");
    }

    #[test]
    fn placeholder_is_filled_from_newest_same_family_model() {
        let mut models = vec![
            real("gpt-6-astra", 5),
            real("gpt-6.2-astra", 2),
            real("gpt-6.2-sol", 3),
            placeholder("gpt-6.3-astra"),
            placeholder("gpt-reserve"),
        ];
        let mut templates = serde_json::Map::new();
        let patched = patch_placeholder_models(&mut models, &mut templates);
        assert_eq!(patched, vec!["gpt-6.3-astra <- gpt-6.2-astra"]);
        let fixed = &models[3];
        assert_eq!(fixed["slug"], "gpt-6.3-astra");
        assert_eq!(fixed["display_name"], "GPT-6.3-Astra");
        assert_eq!(fixed["description"], "real");
        assert_eq!(fixed["priority"], 1);
        assert_eq!(efforts(fixed), vec!["low", "high", "ultra"]);
        // 无系列可参照的占位条目原样保留
        assert!(is_placeholder_model(&models[4]));
        assert!(templates.contains_key("gpt-6.2-astra"));
    }

    #[test]
    fn remembered_templates_cover_relays_without_real_entries() {
        let mut templates = serde_json::Map::new();
        templates.insert("gpt-6.2-astra".into(), real("gpt-6.2-astra", 2));
        let mut models = vec![placeholder("gpt-6.3-astra")];
        let patched = patch_placeholder_models(&mut models, &mut templates);
        assert_eq!(patched, vec!["gpt-6.3-astra <- gpt-6.2-astra"]);
        assert!(!is_placeholder_model(&models[0]));
    }

    #[test]
    fn sets_and_removes_model_catalog_json_in_root_only() {
        let config = "model_provider = \"custom\"\nmodel = \"gpt-6.3-astra\"\nmodel_catalog_json = \"old.json\"\n\n[model_providers.custom]\nbase_url = \"https://relay.test/v1\"\n";
        let set = set_root_model_catalog_json(config, Some(Path::new("/tmp/catalog.json")));
        assert_eq!(set.matches("model_catalog_json").count(), 1);
        assert!(set.contains("model = \"gpt-6.3-astra\"\nmodel_catalog_json = \"/tmp/catalog.json\"\n"));
        let removed = set_root_model_catalog_json(&set, None);
        assert!(!removed.contains("model_catalog_json"));
        assert!(removed.contains("[model_providers.custom]\nbase_url = \"https://relay.test/v1\""));
        assert_eq!(set_root_model_catalog_json(&removed, None), removed);
    }

    #[test]
    fn apply_skips_when_config_points_to_another_relay() {
        let dir = std::env::temp_dir().join(format!("varswitch-catalog-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let config = "model_provider = \"custom\"\nmodel = \"m\"\n\n[model_providers.custom]\nbase_url = \"https://new-relay.invalid/v1\"\n";
        fs::write(dir.join("config.toml"), config).unwrap();
        let result = apply_relay_model_catalog_at(&dir, "https://old-relay.invalid/v1", "k");
        assert!(result.unwrap_err().contains("其他中转"));
        assert_eq!(fs::read_to_string(dir.join("config.toml")).unwrap(), config);
        let _ = fs::remove_dir_all(&dir);
    }
}
