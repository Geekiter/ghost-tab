use serde_json::Value;

use crate::config::ConfigIssue;
use crate::i18n::StatsSummary;

use super::{Engine, STATUS_ID};

impl Engine {
    fn active_config_issue(&self) -> Option<ConfigIssue> {
        let has_key = self.effective_api_key().is_some();
        let issue = self.config.config_issue(has_key)?;
        // Avoid flashing "No Key" before the initial async `winc/getSecret` reply arrives.
        if issue == ConfigIssue::MissingApiKey && !self.api_key_loaded {
            return None;
        }
        Some(issue)
    }

    fn current_doc_sensitive(&mut self) -> bool {
        let Some(doc_id) = self.cursor.as_ref().map(|c| c.document) else {
            return false;
        };
        self.is_doc_sensitive(doc_id)
    }

    fn current_disabled_language(&self) -> Option<String> {
        let doc_id = self.cursor.as_ref()?.document;
        let doc = self.docs.get(doc_id)?;
        self.config
            .is_language_disabled(&doc.language)
            .then(|| doc.language.clone())
    }

    /// Computes and emits a calm, deduplicated `winc/setStatus` update.
    /// Text stays stable as `"GhostTab"` during normal typing so the status bar never jitters,
    /// while durable states (paused, protected file, missing config, error) surface clearly.
    pub(super) fn update_status(&mut self) {
        self.prune_expired_error();

        let (text, tooltip) = if !self.ghost_supported {
            (
                self.locale.status_upgrade_text().to_owned(),
                self.locale.status_upgrade_tooltip().to_owned(),
            )
        } else if !self.is_auto_enabled() {
            (
                self.locale.status_paused_text().to_owned(),
                self.locale.status_paused_tooltip(),
            )
        } else if let Some(issue) = self.active_config_issue() {
            (
                self.locale.status_config_issue_text(issue).to_owned(),
                self.locale.status_config_issue_tooltip(issue).to_owned(),
            )
        } else if self.current_doc_sensitive() {
            (
                self.locale.status_protected_text().to_owned(),
                self.locale.status_protected_tooltip().to_owned(),
            )
        } else if let Some(ref err) = self.last_error {
            (
                format!("GhostTab: {}", err.label),
                self.locale.error_tooltip(&err.detail),
            )
        } else {
            let model = self.config.effective_model().unwrap_or("-");
            let disabled_lang = self.current_disabled_language();
            let tip = self.locale.stats_tooltip(&StatsSummary {
                provider: self.config.provider.display_name(),
                model,
                requests: self.stats.requests,
                cache_served_local: self.stats.cache_served_local,
                cache_hit_ratio: self.stats.cache_hit_ratio(),
                disabled_lang: disabled_lang.as_deref(),
            });
            ("GhostTab".to_owned(), tip)
        };

        if self
            .last_status
            .as_ref()
            .is_some_and(|(prev_t, prev_tip)| prev_t == &text && prev_tip == &tooltip)
        {
            return;
        }
        self.rpc.set_status(STATUS_ID, Some(&text), Some(&tooltip));
        self.last_status = Some((text, tooltip));
    }

    pub(super) fn on_status_clicked(&mut self, params: &Value) {
        if params.get("id").and_then(Value::as_str) != Some(STATUS_ID) {
            return;
        }
        self.prune_expired_error();

        if !self.ghost_supported {
            self.rpc.show_notice(self.locale.status_upgrade_tooltip());
            return;
        }
        if !self.is_auto_enabled() {
            self.toggle_paused();
            return;
        }
        if let Some(issue) = self.active_config_issue() {
            if issue == ConfigIssue::MissingApiKey {
                // Re-fetch from keychain first; if the user already filled the key, status flips
                // straight to ready without showing a stale "No Key" notice.
                self.arm_api_key_poll();
                self.request_api_key(true, None);
                return;
            }
            let notice = self
                .locale
                .notice_config_issue(issue, self.config.provider.display_name());
            self.rpc.show_notice(&notice);
            return;
        }
        if self.current_doc_sensitive() {
            self.rpc.show_notice(self.locale.notice_protected_file());
            return;
        }
        if let Some(err) = self.last_error.take() {
            let notice = self.locale.notice_error_retry(err.label, &err.detail);
            self.rpc.show_notice(&notice);
            self.request_api_key(false, None);
            self.update_status();
            return;
        }
        self.toggle_paused();
    }
}
