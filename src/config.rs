use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub lark: LarkConfig,
    #[serde(default)]
    pub codex: CodexConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    pub projects: HashMap<String, ProjectConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LarkConfig {
    pub allowed_user_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub private_chat_only: bool,
    #[serde(default)]
    pub interactive_cards: bool,
    #[serde(default = "default_lark_command")]
    pub command: PathBuf,
    #[serde(default = "default_approval_timeout")]
    pub approval_timeout_hours: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexConfig {
    #[serde(default = "default_codex_command")]
    pub command: PathBuf,
    #[serde(default = "default_approval_policy")]
    pub approval_policy: String,
    #[serde(default = "default_sandbox")]
    pub sandbox: String,
    #[serde(default = "default_reviewer")]
    pub approvals_reviewer: String,
    #[serde(default)]
    pub model: Option<String>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: default_codex_command(),
            approval_policy: default_approval_policy(),
            sandbox: default_sandbox(),
            approvals_reviewer: default_reviewer(),
            model: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default = "default_max_tasks")]
    pub max_concurrent_tasks: usize,
    #[serde(default)]
    pub allow_session_approval: bool,
    #[serde(default = "default_true")]
    pub prevent_sleep_while_running: bool,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_concurrent_tasks: default_max_tasks(),
            allow_session_approval: false,
            prevent_sleep_while_running: true,
            data_dir: default_data_dir(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub path: PathBuf,
    #[serde(default = "default_project_max_tasks")]
    pub max_concurrent_tasks: usize,
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub raw: Config,
    pub projects: HashMap<String, PathBuf>,
}

impl Config {
    pub fn load(path: &Path) -> Result<ResolvedConfig> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("读取配置失败：{}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("解析配置失败：{}", path.display()))?;
        config.resolve()
    }

    pub fn resolve(self) -> Result<ResolvedConfig> {
        if self.lark.allowed_user_ids.is_empty() {
            bail!("lark.allowed_user_ids 不能为空");
        }
        if self.runtime.max_concurrent_tasks == 0 {
            bail!("runtime.max_concurrent_tasks 必须大于 0");
        }
        if self.projects.is_empty() {
            bail!("至少需要配置一个项目");
        }
        if self.codex.approval_policy != "on-request" {
            bail!("MVP 只允许 codex.approval_policy=on-request");
        }
        if self.codex.sandbox != "workspace-write" {
            bail!("MVP 只允许 codex.sandbox=workspace-write");
        }
        if self.codex.approvals_reviewer != "user" {
            bail!("MVP 只允许 codex.approvals_reviewer=user");
        }

        let mut projects = HashMap::new();
        for (alias, project) in &self.projects {
            if !is_valid_alias(alias) {
                bail!("非法项目别名 {alias:?}；只允许字母、数字、- 和 _");
            }
            if project.max_concurrent_tasks == 0 {
                bail!("项目 {alias} 的 max_concurrent_tasks 必须大于 0");
            }
            let canonical = project.path.canonicalize().with_context(|| {
                format!("项目 {alias} 的路径不存在：{}", project.path.display())
            })?;
            if !canonical.is_dir() {
                bail!("项目 {alias} 不是目录：{}", canonical.display());
            }
            projects.insert(alias.clone(), canonical);
        }

        Ok(ResolvedConfig {
            raw: self,
            projects,
        })
    }
}

pub fn default_config_path() -> PathBuf {
    default_data_dir().join("config.toml")
}

fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lark-codex-agent")
}

fn is_valid_alias(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn default_true() -> bool {
    true
}
fn default_lark_command() -> PathBuf {
    PathBuf::from("lark-cli")
}
fn default_codex_command() -> PathBuf {
    PathBuf::from("codex")
}
fn default_approval_timeout() -> u64 {
    24
}
fn default_max_tasks() -> usize {
    1
}
fn default_project_max_tasks() -> usize {
    1
}
fn default_approval_policy() -> String {
    "on-request".into()
}
fn default_sandbox() -> String {
    "workspace-write".into()
}
fn default_reviewer() -> String {
    "user".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolves_and_canonicalizes_project_paths() {
        let dir = tempdir().unwrap();
        let mut projects = HashMap::new();
        projects.insert(
            "demo".into(),
            ProjectConfig {
                path: dir.path().into(),
                max_concurrent_tasks: 1,
            },
        );
        let resolved = Config {
            lark: LarkConfig {
                allowed_user_ids: vec!["ou_test".into()],
                private_chat_only: true,
                interactive_cards: false,
                command: "lark-cli".into(),
                approval_timeout_hours: 24,
            },
            codex: CodexConfig::default(),
            runtime: RuntimeConfig::default(),
            projects,
        }
        .resolve()
        .unwrap();
        assert_eq!(
            resolved.projects["demo"],
            dir.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn rejects_unsafe_codex_permissions() {
        let dir = tempdir().unwrap();
        let mut projects = HashMap::new();
        projects.insert(
            "demo".into(),
            ProjectConfig {
                path: dir.path().into(),
                max_concurrent_tasks: 1,
            },
        );
        let codex = CodexConfig {
            sandbox: "dangerFullAccess".into(),
            ..CodexConfig::default()
        };
        let result = Config {
            lark: LarkConfig {
                allowed_user_ids: vec!["ou_test".into()],
                private_chat_only: true,
                interactive_cards: false,
                command: "lark-cli".into(),
                approval_timeout_hours: 24,
            },
            codex,
            runtime: RuntimeConfig::default(),
            projects,
        }
        .resolve();
        assert!(result.unwrap_err().to_string().contains("workspace-write"));
    }
}
