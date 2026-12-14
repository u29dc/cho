//! Append-only CLI audit log.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use fs2::FileExt;

use cho_sdk::client::{HttpObserver, HttpRequestEvent, HttpResponseEvent};
use cho_sdk::error::{ChoSdkError, Result};
use cho_sdk::home;

const MAX_AUDIT_FIELD_CHARS: usize = 8_192;
const REDACTED: &str = "[REDACTED]";

/// CLI audit logger backed by `history.log`.
#[derive(Clone)]
pub struct AuditLogger {
    path: PathBuf,
    run_id: String,
    lock: Arc<Mutex<()>>,
}

impl AuditLogger {
    /// Creates an audit logger for the given run id.
    pub fn new(run_id: String) -> Result<Self> {
        let path = home::history_log_path()?;

        // Opening in append mode cannot truncate an existing log if two
        // commands race during the first invocation.
        open_log(&path)?;
        Ok(Self {
            path,
            run_id,
            lock: Arc::new(Mutex::new(())),
        })
    }

    /// Logs an event with arbitrary fields.
    pub fn log_event(&self, event: &str, fields: &[(&str, String)]) -> Result<()> {
        let _guard = self.lock.lock().map_err(|_| {
            audit_unavailable_error(ChoSdkError::Config {
                message: "Audit log lock was poisoned".to_string(),
            })
        })?;

        let timestamp = Utc::now().to_rfc3339();
        let mut line = format!("{} | run={} | event={}", timestamp, self.run_id, event);

        for (key, value) in fields {
            line.push_str(" | ");
            line.push_str(key);
            line.push('=');
            line.push_str(&escape_field(value));
        }

        line.push('\n');

        let mut file = open_log(&self.path)?;
        file.lock_exclusive().map_err(|e| {
            audit_unavailable_error(ChoSdkError::Config {
                message: format!("Failed locking history log {}: {e}", self.path.display()),
            })
        })?;

        let write_result = file.write_all(line.as_bytes()).map_err(|e| {
            audit_unavailable_error(ChoSdkError::Config {
                message: format!("Failed writing history log {}: {e}", self.path.display()),
            })
        });

        let unlock_result = FileExt::unlock(&file).map_err(|e| {
            audit_unavailable_error(ChoSdkError::Config {
                message: format!("Failed unlocking history log {}: {e}", self.path.display()),
            })
        });

        write_result?;
        unlock_result?;

        Ok(())
    }

    /// Logs command invocation start.
    pub fn log_command_start(&self, tool: &str, argv: &[String]) -> Result<()> {
        self.log_event(
            "command.start",
            &[
                ("tool", tool.to_string()),
                ("argv", sanitize_argv(argv).join(" ")),
            ],
        )
    }

    /// Logs structured command input.
    pub fn log_command_input(&self, tool: &str, input: &str) -> Result<()> {
        let sanitized = sanitize_payload_for_audit(input);
        self.log_event(
            "command.input",
            &[("tool", tool.to_string()), ("input", sanitized)],
        )
    }

    /// Logs command output payload.
    pub fn log_command_output(&self, tool: &str, output: &str) -> Result<()> {
        let sanitized = sanitize_payload_for_audit(output);
        self.log_event(
            "command.output",
            &[("tool", tool.to_string()), ("output", sanitized)],
        )
    }

    /// Logs command completion.
    pub fn log_command_end(&self, tool: &str, exit_code: i32, elapsed_ms: u64) -> Result<()> {
        self.log_event(
            "command.end",
            &[
                ("tool", tool.to_string()),
                ("exit_code", exit_code.to_string()),
                ("elapsed_ms", elapsed_ms.to_string()),
            ],
        )
    }

    /// Verifies append access to the log file.
    pub fn verify_writable(&self) -> Result<()> {
        self.log_event("audit.verify", &[("status", "ok".to_string())])
    }
}

impl HttpObserver for AuditLogger {
    fn on_request(&self, event: &HttpRequestEvent) -> Result<()> {
        self.log_event(
            "http.request",
            &[
                ("method", event.method.clone()),
                ("url", sanitize_url(&event.url)),
                (
                    "query",
                    event
                        .query
                        .iter()
                        .map(|(k, v)| sanitize_pair(k, v))
                        .collect::<Vec<_>>()
                        .join("&"),
                ),
                ("has_body", event.has_body.to_string()),
                ("mutating", event.mutating.to_string()),
            ],
        )
    }

    fn on_response(&self, event: &HttpResponseEvent) -> Result<()> {
        self.log_event(
            "http.response",
            &[
                ("method", event.method.clone()),
                ("url", sanitize_url(&event.url)),
                (
                    "status",
                    event
                        .status
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "none".to_string()),
                ),
                ("elapsed_ms", event.elapsed_ms.to_string()),
                (
                    "retry_after",
                    event
                        .retry_after
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "none".to_string()),
                ),
                (
                    "error",
                    event.error.clone().unwrap_or_else(|| "none".to_string()),
                ),
            ],
        )
    }
}

pub fn audit_unavailable_error(err: ChoSdkError) -> ChoSdkError {
    match err {
        ChoSdkError::Config { message } if message.contains("AUDIT_LOG_UNAVAILABLE") => {
            ChoSdkError::Config { message }
        }
        other => ChoSdkError::Config {
            message: format!("AUDIT_LOG_UNAVAILABLE: {other}"),
        },
    }
}

fn open_log(path: &std::path::Path) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|e| {
        audit_unavailable_error(ChoSdkError::Config {
            message: format!("Failed opening history log {}: {e}", path.display()),
        })
    })
}

fn escape_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('|', "\\|")
}

fn sanitize_url(value: &str) -> String {
    if !value.starts_with("https://") && !value.starts_with("http://") {
        return value.to_owned();
    }
    let Ok(mut url) = url::Url::parse(value) else {
        return REDACTED.to_owned();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn sanitize_pair(key: &str, value: &str) -> String {
    let safe = if is_sensitive_key(key) {
        REDACTED.to_owned()
    } else {
        sanitize_url(value)
    };
    format!("{key}={safe}")
}

fn sanitize_argv(argv: &[String]) -> Vec<String> {
    let mut redact_next = false;
    argv.iter()
        .map(|arg| {
            if std::mem::take(&mut redact_next) {
                return REDACTED.to_owned();
            }
            if matches!(
                arg.as_str(),
                "--client-secret" | "auth.client_secret" | "--query"
            ) {
                redact_next = true;
                return arg.clone();
            }
            if arg.starts_with("--query=") {
                return format!("--query={REDACTED}");
            }
            if arg.starts_with("https://") || arg.starts_with("http://") {
                return sanitize_url(arg);
            }
            match arg.split_once('=') {
                Some((key, value)) => sanitize_pair(key, value),
                None => arg.clone(),
            }
        })
        .collect()
}

fn sanitize_payload_for_audit(payload: &str) -> String {
    let redacted = redact_structured_payload(payload).unwrap_or_else(|| payload.to_string());
    truncate_audit_field(&redacted, MAX_AUDIT_FIELD_CHARS)
}

fn redact_structured_payload(payload: &str) -> Option<String> {
    let mut value = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    redact_json_value(&mut value);
    serde_json::to_string(&value).ok()
}

fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *entry = serde_json::Value::String(REDACTED.to_string());
                } else {
                    redact_json_value(entry);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        serde_json::Value::String(value)
            if value.starts_with("http://") || value.starts_with("https://") =>
        {
            *value = sanitize_url(value);
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    if matches!(
        key.as_str(),
        "content" | "content_src" | "signature" | "apikey"
    ) {
        return true;
    }
    [
        "password",
        "secret",
        "token",
        "authorization",
        "api_key",
        "statement",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

fn truncate_audit_field(value: &str, max_chars: usize) -> String {
    let total_chars = value.chars().count();
    if total_chars <= max_chars {
        return value.to_string();
    }

    let truncated = value.chars().take(max_chars).collect::<String>();
    format!(
        "{truncated}...[TRUNCATED {} CHARS]",
        total_chars - max_chars
    )
}

#[cfg(test)]
mod tests {
    use super::{sanitize_argv, sanitize_payload_for_audit};

    fn to_vec(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    #[test]
    fn sanitize_argv_redacts_client_secret_flag_forms() {
        let sanitized = sanitize_argv(&to_vec(&["cho", "--client-secret", "topsecret"]));
        assert_eq!(sanitized, to_vec(&["cho", "--client-secret", "[REDACTED]"]));

        let sanitized = sanitize_argv(&to_vec(&["cho", "--client-secret=topsecret"]));
        assert_eq!(sanitized, to_vec(&["cho", "--client-secret=[REDACTED]"]));
    }

    #[test]
    fn sanitize_argv_redacts_config_set_secret_value() {
        let sanitized = sanitize_argv(&to_vec(&[
            "cho",
            "config",
            "set",
            "auth.client_secret",
            "topsecret",
        ]));

        assert_eq!(
            sanitized,
            to_vec(&["cho", "config", "set", "auth.client_secret", "[REDACTED]",])
        );
    }

    #[test]
    fn sanitize_argv_redacts_inline_config_key_value_form() {
        let sanitized = sanitize_argv(&to_vec(&["cho", "auth.client_secret=topsecret"]));
        assert_eq!(sanitized, to_vec(&["cho", "auth.client_secret=[REDACTED]"]));
    }

    #[test]
    fn sanitize_payload_for_audit_redacts_sensitive_json_keys() {
        let payload = serde_json::json!({
            "access_token": "abc",
            "nested": {
                "client_secret": "xyz"
            },
            "regular": "value"
        })
        .to_string();

        let sanitized = sanitize_payload_for_audit(&payload);
        assert!(sanitized.contains("\"access_token\":\"[REDACTED]\""));
        assert!(sanitized.contains("\"client_secret\":\"[REDACTED]\""));
        assert!(!sanitized.contains("abc"));
        assert!(!sanitized.contains("xyz"));
    }

    #[test]
    fn sanitize_payload_for_audit_truncates_large_values() {
        let payload = "x".repeat(9_000);
        let sanitized = sanitize_payload_for_audit(&payload);
        assert!(sanitized.contains("[TRUNCATED"));
        assert!(sanitized.len() < 9_000);
    }

    #[test]
    fn query_values_and_encoded_attachments_are_absent_from_history() {
        let signed = "https://host.invalid/a?signature=sensitive#frag";
        let args = sanitize_argv(&to_vec(&[
            "cho",
            "--query",
            "token=sensitive",
            "--query=signature=sensitive",
            signed,
            "--client-secret=sensitive",
        ]))
        .join(" ");
        assert!(!args.contains("sensitive"));
        let value = serde_json::json!({
            "url": signed, "pdf": {"content":"sensitive"}, "content_src":"sensitive", "file_name":"test.pdf"
        });
        let output = sanitize_payload_for_audit(&value.to_string());
        assert!(output.contains("test.pdf"));
        assert!(!output.contains("sensitive"));
    }

    #[test]
    fn opening_history_preserves_prior_entries() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.log");
        let first = super::open_log(&path).unwrap();
        std::fs::write(&path, b"old entry").unwrap();
        let _second = super::open_log(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old entry");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(first.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }
}
