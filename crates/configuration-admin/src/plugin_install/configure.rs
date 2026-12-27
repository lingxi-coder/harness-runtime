//! Installed-plugin options. Configuration never reinstalls, enables or
//! executes a plugin. The registry lock is shared with install/uninstall.
use super::*;
use serde_json::json;

/// Read options, or apply the supplied single-line strings. Only user installs
/// are eligible for the shared user settings and credential namespace.
pub async fn configure_with_credential_factory<F, Fut>(
    id: &str,
    home: &Path,
    cwd: &Path,
    values: Option<&Map<String, Value>>,
    credentials: F,
) -> Result<Value, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Arc<secret::CredentialManager>, String>>,
{
    let dir = home.join("plugins");
    let mut tx = plugin::installed::InstalledRegistryTransaction::begin(&dir)?;
    let ConfigSchema {
        display,
        fields: mut schema,
        sensitive,
    } = installed_schema(id, home, &dir, tx.document())?;
    let mut pairs = Vec::new();
    for (key, raw) in values.into_iter().flatten() {
        let Some(field) = schema.get(key) else {
            let keys = schema
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let message = format!("This plugin has no option \"{key}\". Known options: {keys}.");
            return Ok(
                json!({"pluginId":id, "displayName":display, "refused":{"message":message}}),
            );
        };
        // The loader reads the credential store only for fields still
        // declared sensitive. Never copy a former secret to settings, or
        // claim to have configured a key the loader can no longer read.
        if sensitive.contains(key) && !field_is_sensitive(&schema, key) {
            return Ok(json!({"pluginId":id, "displayName":display, "refused":{
                "option":key,
                "message":"This option was previously sensitive. Restore its sensitive declaration before updating it."
            }}));
        }
        let raw = raw
            .as_str()
            .ok_or("Plugin option values must be strings.")?;
        let value = match parse_value(field, raw) {
            Ok(value) => value,
            Err(message) => {
                return Ok(
                    json!({"pluginId":id,"displayName":display,"refused":{"option":key,"message":message}}),
                )
            }
        };
        pairs.push(ConfigPair {
            key: key.clone(),
            value,
            raw_value: raw.trim().to_string(),
        });
    }
    let settings_path = scope_path(WritableScope::User, home, cwd);
    require_regular_settings(&settings_path)?;
    let settings = read_settings_source(&settings_path)?;
    let options = source_object_field(
        &source_object_field(&source_object_field(&settings, "pluginConfigs"), id),
        "options",
    );
    let store = if schema.values().any(|field| field["sensitive"] == true) {
        Some(credentials().await?)
    } else {
        None
    };
    let mut previous = Vec::new();
    let mut inputs = Map::new();
    let mut choices = Map::new();
    let mut configured = Vec::new();
    let mut unconfigured = Vec::new();
    for (key, field) in &mut schema {
        let update = pairs.iter().find(|pair| pair.key == *key);
        let (set, input) = if sensitive.contains(key) && field["sensitive"] != true {
            // Mask both the configured value and its default in the inspector.
            field["sensitive"] = Value::Bool(true);
            (false, String::new())
        } else if sensitive.contains(key) {
            let manager = store
                .as_ref()
                .ok_or("Plugin credential storage unavailable.")?;
            let old = manager
                .get_plugin_secret(id, key)
                .await
                .map_err(|_| "Failed to read plugin credential.")?;
            let set = update.map_or_else(|| old.is_some(), |pair| !pair.raw_value.is_empty());
            if update.is_some() {
                previous.push((
                    key.clone(),
                    old.map(|secret| secret.expose_secret().clone()),
                ));
            }
            (set, String::new())
        } else {
            let saved = options
                .get_property(key)
                .and_then(|v| v.to_projection().ok())
                .and_then(|v| v.to_json_string().ok())
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            let current = update.map(|pair| &pair.value).or(saved.as_ref());
            let set = current.is_some_and(|v| !v.is_null() && v != "");
            let input = match current.or_else(|| field.get("default")) {
                Some(Value::String(value)) => value.clone(),
                Some(value) if value.is_boolean() || value.is_number() => value.to_string(),
                _ => String::new(),
            };
            (set, input)
        };
        inputs.insert(key.clone(), input.into());
        if field["type"] == "boolean" {
            choices.insert(key.clone(), json!(["true", "false"]));
        }
        if set {
            configured.push(key.clone());
        } else {
            unconfigured.push(key.clone());
        }
    }
    if values.is_none() {
        return Ok(
            json!({"pluginId":id,"displayName":display,"schema":schema,"inputs":inputs,
            "choices":choices,"configured":configured,"unconfigured":unconfigured}),
        );
    }
    if !pairs.is_empty() {
        // The manifest and every input have been validated before the first
        // write. Roll back in reverse order if any later persistence fails.
        if let Some(manager) = &store {
            for (index, (key, _)) in previous.iter().enumerate() {
                let pair = pairs
                    .iter()
                    .find(|pair| pair.key == *key)
                    .expect("pending update");
                let result = if pair.raw_value.is_empty() {
                    manager.delete_plugin_secret(id, key).await
                } else {
                    manager.set_plugin_secret(id, key, &pair.raw_value).await
                };
                if result.is_err() {
                    rollback_plugin_secrets(manager, id, &previous[..=index]).await;
                    return Err("Failed to save plugin credential.".into());
                }
            }
        }
        let mut journal = SettingsRollbackJournal::default();
        // Opening the credential broker can wait for user interaction. A
        // replacement symlink must not redirect this write to another file.
        let result = require_regular_settings(&settings_path)
            .and_then(|()| {
                persist_plugin_options_with_journal(
                    WritableScope::User,
                    home,
                    cwd,
                    id,
                    &schema,
                    &pairs,
                    Some(&mut journal),
                )
            })
            .and_then(|()| {
                if remember_sensitive_config_keys(tx.document_mut(), id, &sensitive) {
                    tx.persist()?;
                }
                Ok(())
            });
        if let Err(error) = result {
            journal.rollback();
            if let Some(manager) = &store {
                rollback_plugin_secrets(manager, id, &previous).await;
            }
            return Err(error);
        }
    }
    Ok(
        json!({"pluginId":id,"displayName":display,"saved":pairs.iter().map(|p|&p.key).collect::<Vec<_>>(),"unconfigured":unconfigured}),
    )
}

fn require_regular_settings(path: &Path) -> Result<(), String> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("Plugin settings require a regular user settings file.".into()),
    }
}

struct ConfigSchema {
    display: String,
    fields: Map<String, Value>,
    sensitive: BTreeSet<String>,
}

fn installed_schema(
    id: &str,
    home: &Path,
    dir: &Path,
    registry: &Value,
) -> Result<ConfigSchema, String> {
    let missing = || {
        format!("No installed plugin has the id \"{id}\". Use its full id (name@marketplace), as `lingxi-cli plugin list` shows it.")
    };
    let (name, market) = id
        .split_once('@')
        .filter(|(name, market)| {
            !name.is_empty()
                && !market.is_empty()
                && !market.contains('@')
                && !id.contains(['/', '\\'])
        })
        .ok_or_else(missing)?;
    let records = registry["plugins"][id].as_array().ok_or_else(missing)?;
    let mut users = records.iter().filter(|row| row["scope"] == "user");
    let Some(record) = users.next() else {
        return Err("Plugin configuration is only available for user-scope installations.".into());
    };
    if users.next().is_some()
        || records.iter().any(|row| row["scope"] == "managed")
        || plugin_policy::managed_locked_plugin_names().contains(name)
    {
        return Err("This plugin's configuration is restricted.".into());
    }
    let source = crate::plugin_settings::marketplace_source(home, market);
    plugin_policy::ensure_marketplace_source_allowed(Some(market), source.as_ref())?;
    let version = record["version"].as_str().unwrap_or("unknown");
    let expected = dir
        .join("cache")
        .join(sanitize(market, false))
        .join(sanitize(name, false))
        .join(sanitize(version, true));
    let root = record["installPath"]
        .as_str()
        .and_then(|path| confined_cache_record_path(dir, Path::new(path)))
        .ok_or_else(missing)?;
    if Some(&root) != confined_cache_record_path(dir, &expected).as_ref() {
        return Err(missing());
    }
    let path = branding::plugin_manifest_path(&root).map_err(|_| missing())?;
    if !path
        .parent()
        .and_then(|dir| dir.symlink_metadata().ok())
        .is_some_and(|meta| meta.is_dir())
        || !path.symlink_metadata().is_ok_and(|meta| meta.is_file())
    {
        return Err(missing());
    }
    let manifest: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(missing)?;
    if manifest["name"] != name {
        return Err(missing());
    }
    let display = manifest["displayName"].as_str().unwrap_or(name);
    let mut schema = match manifest.get("userConfig") {
        None => Map::new(),
        Some(Value::Object(schema)) => schema.clone(),
        _ => return Err("Invalid plugin option schema.".into()),
    };
    // A field previously marked sensitive in ANY scope stays sensitive even
    // if an updated cache manifest omits the flag.
    let mut sensitive = sensitive_config_keys_from_schema(&schema);
    sensitive.extend(sensitive_config_keys_for_plugin_records(
        dir, registry, id, None,
    ));
    for (key, field) in &mut schema {
        if !key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || serde_json::from_value::<plugin::UserConfigField>(field.clone()).is_err()
        {
            return Err("Invalid plugin option schema.".into());
        }
        if sensitive.contains(key) {
            if let Some(map) = field.as_object_mut() {
                map.remove("default");
            }
        }
    }
    Ok(ConfigSchema {
        display: display.to_string(),
        fields: schema,
        sensitive,
    })
}

fn parse_value(field: &Value, raw: &str) -> Result<Value, String> {
    let title = field["title"].as_str().unwrap_or("Option");
    if raw.contains(['\r', '\n']) {
        return Err(format!("{title} must be a single line."));
    }
    let raw = raw.trim();
    if raw.is_empty() {
        return if field["required"] == true {
            Err(format!("{title} is required but not provided"))
        } else {
            Ok(Value::String(String::new()))
        };
    }
    match field["type"].as_str() {
        Some("boolean") => match raw.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true.into()),
            "false" | "0" | "no" | "off" => Ok(false.into()),
            _ => Err(format!(
                "{title} must be true or false (or 1/0, yes/no, on/off)."
            )),
        },
        Some("number") => {
            let min = field["min"].as_f64();
            let max = field["max"].as_f64();
            let value = raw.parse::<f64>().ok().filter(|n| {
                n.is_finite() && min.is_none_or(|min| *n >= min) && max.is_none_or(|max| *n <= max)
            });
            let Some(value) = value else {
                let range = match (min, max) {
                    (Some(a), Some(b)) => format!(" between {a} and {b}"),
                    (Some(a), None) => format!(" at least {a}"),
                    (None, Some(b)) => format!(" at most {b}"),
                    _ => String::new(),
                };
                return Err(format!("{title}: It takes a number{range}."));
            };
            if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
                Ok(json!(value as i64))
            } else {
                Ok(json!(value))
            }
        }
        _ => Ok(raw.into()),
    }
}
