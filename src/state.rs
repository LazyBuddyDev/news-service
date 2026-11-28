//! Per-install service state. The service has no automatic refresh thread.
use crate::{feeds, protocol};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::PathBuf,
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preferences {
    pub auto_refresh: bool,
    pub refresh_minutes: u32,
    pub followed: Vec<String>,
    pub hidden: Vec<String>,
    pub order: Vec<String>,
    pub default_followed: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            auto_refresh: true,
            refresh_minutes: 5,
            followed: vec![],
            hidden: vec![],
            order: vec![],
            default_followed: false,
        }
    }
}
impl Preferences {
    fn valid(&self) -> bool {
        (1..=60).contains(&self.refresh_minutes)
            && [&self.followed, &self.hidden, &self.order]
                .iter()
                .all(|ids| {
                    let unique: BTreeSet<_> = ids.iter().collect();
                    unique.len() == ids.len()
                        && ids.iter().all(|id| {
                            (0..feeds::SOURCE_COUNT).any(|index| feeds::source_id(index) == id)
                        })
                })
    }
}
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    preferences: Preferences,
    cache: BTreeMap<String, Value>,
}

impl Saved {
    fn valid(&self) -> bool {
        self.preferences.valid()
            && self.cache.values().all(|row| {
                row["stories"].as_array().is_some_and(|stories| {
                    stories
                        .iter()
                        .all(|story| story["title"].is_string() && story["url"].is_string())
                })
            })
    }
}

pub struct Service {
    path: Option<PathBuf>,
    saved: Saved,
    valid: bool,
    diagnostic: Option<Value>,
}
impl Service {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut service = Self {
            path,
            saved: Saved::default(),
            valid: true,
            diagnostic: None,
        };
        if let Some(path) = &service.path {
            let read = fs::metadata(path).and_then(|metadata| {
                if metadata.len() > 8 * 1024 * 1024 {
                    Err(io::Error::other("news state too large"))
                } else {
                    fs::read(path)
                }
            });
            match read {
                Ok(bytes) => match serde_json::from_slice::<Saved>(&bytes) {
                    Ok(saved) if bytes.len() <= 8 * 1024 * 1024 && saved.valid() => {
                        service.saved = saved
                    }
                    Ok(_) => {
                        service.valid = false;
                        service.diagnostic = Some(crate::failure::diagnostic(
                            "validate_state",
                            "kind=invalid_state".into(),
                            "state::Service::new",
                        ));
                    }
                    Err(error) => {
                        service.valid = false;
                        service.diagnostic = Some(crate::failure::diagnostic(
                            "parse_state",
                            crate::failure::Detail(&error).to_string(),
                            "state::Service::new",
                        ));
                    }
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    service.valid = false;
                    service.diagnostic = Some(crate::failure::diagnostic(
                        "read_state",
                        crate::failure::Detail(&error).to_string(),
                        "state::Service::new",
                    ));
                }
            }
        }
        service
    }

    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("LAZYBUDDY_NEWS_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("LAZYBUDDY_DATA_DIR")
                    .map(|path| PathBuf::from(path).join("services/news"))
            })
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(|path| PathBuf::from(path).join("LazyBuddyNews"))
            })
            .map(|root| root.join("state.json"))
    }

    fn save(&self) -> io::Result<()> {
        if !self.valid {
            return Err(io::Error::other("existing news state is unreadable"));
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        fs::create_dir_all(path.parent().expect("service state directory"))?;
        let temporary = path.with_extension("tmp");
        let mut file = fs::File::create(&temporary)?;
        serde_json::to_writer(&mut file, &self.saved)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, path)
    }
    fn remember(&mut self, reply: &mut Value, updated_ms: u64) {
        for row in reply["data"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter(|row| row["ok"] == true)
        {
            if let Some(id) = row["id"].as_str().map(str::to_owned) {
                row["updated"] = json!(updated_ms / 1000);
                row["updated_ms"] = json!(updated_ms);
                self.saved.cache.insert(id, row.clone());
            }
        }
    }

    pub fn handle(&mut self, client: &ureq::Agent, bytes: &[u8]) -> Value {
        if bytes.len() > protocol::MAX_REQUEST_BYTES {
            return protocol::handle(client, bytes);
        }
        let request = serde_json::from_slice::<Value>(bytes).unwrap_or_default();
        let id = request["id"].as_str().unwrap_or("");
        let error = |code: &str| {
            let mut reply = json!({"version":1,"id":id,"ok":false,"error":{"code":code}});
            if code == "state_unreadable" {
                reply["error"]["diagnostic"] = json!(self.diagnostic);
            }
            reply
        };
        let method = request["method"].as_str().unwrap_or("");
        if method == "fetch" && !self.valid {
            return error("state_unreadable");
        }
        if matches!(method, "state" | "preferences" | "configure") {
            if !request["version"].is_u64()
                || !request["id"].is_string()
                || request.as_object().is_none_or(|root| {
                    root.keys()
                        .any(|key| !matches!(key.as_str(), "version" | "id" | "method" | "args"))
                })
            {
                return error("invalid_request");
            }
            if request["version"] != 1 {
                return error("unsupported_version");
            }
            if !self.valid {
                return error("state_unreadable");
            }
            if method == "configure" {
                let Ok(preferences) =
                    serde_json::from_value::<Preferences>(request["args"]["preferences"].clone())
                else {
                    return error("invalid_preferences");
                };
                if !preferences.valid()
                    || request["args"]
                        .as_object()
                        .is_none_or(|args| args.len() != 1)
                {
                    return error("invalid_preferences");
                }
                let previous = self.saved.preferences.clone();
                self.saved.preferences = preferences;
                if let Err(cause) = self.save() {
                    self.saved.preferences = previous;
                    let mut reply = error("state_save_failed");
                    reply["error"]["diagnostic"] = crate::failure::diagnostic(
                        "save_state",
                        crate::failure::Detail(&cause).to_string(),
                        "state::Service::handle",
                    );
                    return reply;
                }
            } else if request
                .get("args")
                .is_some_and(|args| args.as_object().is_none_or(|args| !args.is_empty()))
            {
                return error("invalid_request");
            }
            let data = if method == "state" {
                serde_json::to_value(&self.saved).expect("news state serializable")
            } else {
                json!({"preferences":self.saved.preferences})
            };
            return json!({"version":1,"id":id,"ok":true,"data":data});
        }
        let mut reply = protocol::handle(client, bytes);
        if method == "fetch" && reply["ok"] == true {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            self.remember(&mut reply, stamp);
            if let Err(cause) = self.save() {
                reply["warning"] = json!("state_save_failed");
                reply["diagnostic"] = crate::failure::diagnostic(
                    "save_state",
                    crate::failure::Detail(&cause).to_string(),
                    "state::Service::handle",
                );
            }
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn corrupt_cached_stories_are_not_forwarded_or_overwritten() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("corrupt-cache-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("state.json");
        let bytes = br#"{"preferences":{},"cache":{"zhihu-hot-search":{"id":"zhihu-hot-search","ok":true,"stories":{"title":"invalid"}}}}"#;
        fs::write(&path, bytes).unwrap();
        let mut service = Service::new(Some(path.clone()));
        let client = feeds::client();
        let reply = service.handle(&client, br#"{"version":1,"id":"s","method":"state"}"#);
        assert_eq!(reply["error"]["code"], "state_unreadable");
        assert_eq!(reply["error"]["diagnostic"]["stage"], "validate_state");
        let reply = service.handle(
            &client,
            br#"{"version":1,"id":"c","method":"configure","args":{"preferences":{}}}"#,
        );
        assert_eq!(reply["error"]["code"], "state_unreadable");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn save_failure_reports_cause_and_rolls_back_preferences() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("diagnostic-save-{}", std::process::id()));
        let path = root.join("state.json");
        let mut service = Service::new(Some(path.clone()));
        fs::create_dir_all(&path).unwrap();
        let reply = service.handle(&feeds::client(), br#"{"version":1,"id":"s","method":"configure","args":{"preferences":{"refresh_minutes":10}}}"#);
        assert_eq!(reply["error"]["code"], "state_save_failed");
        assert_eq!(reply["error"]["diagnostic"]["stage"], "save_state");
        assert!(
            reply["error"]["diagnostic"]["detail"]
                .as_str()
                .unwrap()
                .contains("kind=io")
        );
        assert_eq!(service.saved.preferences.refresh_minutes, 5);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn state_methods_preserve_protocol_error_codes() {
        let mut service = Service::new(None);
        let client = feeds::client();
        assert_eq!(
            service.handle(&client, br#"{"version":2,"id":"s","method":"state"}"#)["error"]["code"],
            "unsupported_version"
        );
        let mut oversized = br#"{"version":1,"id":"s","method":"state"}"#.to_vec();
        oversized.resize(protocol::MAX_REQUEST_BYTES + 1, b' ');
        assert_eq!(
            service.handle(&client, &oversized)["error"]["code"],
            "request_too_large"
        );
    }

    #[test]
    fn unreadable_state_reports_safe_cause_and_preserves_original() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("diagnostic-state-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("state.json");
        fs::write(&path, b"secret invalid JSON").unwrap();
        let mut service = Service::new(Some(path.clone()));
        let reply = service.handle(
            &feeds::client(),
            br#"{"version":1,"id":"s","method":"state"}"#,
        );
        assert_eq!(reply["error"]["diagnostic"]["stage"], "parse_state");
        assert_eq!(reply["error"]["diagnostic"]["stack"][0]["file"], "state.rs");
        assert!(!reply.to_string().contains("secret"));
        assert_eq!(fs::read(&path).unwrap(), b"secret invalid JSON");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn successful_fetches_report_the_same_freshness_as_the_saved_cache() {
        let mut service = Service::new(None);
        service.saved.cache.insert(
            "second".into(),
            json!({"id":"second","ok":true,"stories":["old"]}),
        );
        let mut reply =
            json!({"data":[{"id":"first","ok":true,"stories":[]},{"id":"second","ok":false}]});
        service.remember(&mut reply, 1234567);
        assert_eq!(reply["data"][0]["updated_ms"], 1234567);
        assert_eq!(service.saved.cache["first"]["updated_ms"], 1234567);
        assert_eq!(service.saved.cache["second"]["stories"], json!(["old"]));
    }
    #[test]
    fn preferences_validate_sources_and_persist_without_network() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("qa-news-state-{}", std::process::id()));
        let path = root.join("state.json");
        let mut service = Service::new(Some(path.clone()));
        let client = feeds::client();
        let request = |preferences: Value| {
            serde_json::to_vec(&json!({"version":1,"id":"settings","method":"configure","args":{"preferences":preferences}})).unwrap()
        };
        assert_eq!(
            service.handle(&client, &request(json!({"refresh_minutes":0})))["ok"],
            false
        );
        assert_eq!(
            service.handle(&client, &request(json!({"followed":["missing"]})))["ok"],
            false
        );
        assert_eq!(
            service.handle(&client, &request(json!({"refresh_minutes":10})))["ok"],
            true
        );
        let mut restored = Service::new(Some(path.clone()));
        assert_eq!(
            restored.handle(&client, br#"{"version":1,"id":"restore","method":"state"}"#)["data"]["preferences"]
                ["refresh_minutes"],
            10
        );
        fs::write(&path, b"broken").unwrap();
        assert_eq!(
            Service::new(Some(path.clone())).handle(&client, &request(json!({})))["error"]["code"],
            "state_unreadable"
        );
        assert_eq!(
            Service::new(Some(path.clone())).handle(
                &client,
                br#"{"version":1,"id":"refresh","method":"fetch","args":{"sources":["zhihu"]}}"#
            )["error"]["code"],
            "state_unreadable"
        );
        assert_eq!(fs::read(path).unwrap(), b"broken");
        fs::remove_dir_all(root).unwrap();
    }
}
