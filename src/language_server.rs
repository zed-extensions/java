use zed_extension_api::{
    self as zed, CodeLabel, LanguageServerId, Worktree,
    lsp::{Completion, Symbol},
    serde_json::Value,
};

use crate::config::lsp_settings;

pub trait LanguageServer {
    const SERVER_ID: &'static str;

    fn command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command>;

    fn initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>>;

    fn workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        match lsp_settings(language_server_id, worktree) {
            Some(settings) => Ok(Some(settings)),
            None => self
                .initialization_options(language_server_id, worktree)
                .map(|opts| opts.and_then(|o| o.get("settings").cloned())),
        }
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        _completion: Completion,
    ) -> Option<CodeLabel> {
        None
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        _symbol: Symbol,
    ) -> Option<CodeLabel> {
        None
    }
}
