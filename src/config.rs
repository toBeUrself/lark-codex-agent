use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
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
    #[serde(default)]
    pub environment: HashMap<String, String>,
    #[serde(default)]
    pub keychain_environment: HashMap<String, KeychainSecret>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeychainSecret {
    pub service: String,
    pub account: String,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: default_codex_command(),
            approval_policy: default_approval_policy(),
            sandbox: default_sandbox(),
            approvals_reviewer: default_reviewer(),
            model: None,
            environment: HashMap::new(),
            keychain_environment: HashMap::new(),
        }
    }
}

impl CodexConfig {
    pub fn resolve_environment(&self) -> Result<HashMap<String, String>> {
        self.resolve_environment_with(read_keychain_secret)
    }

    fn resolve_environment_with<F>(&self, mut read_secret: F) -> Result<HashMap<String, String>>
    where
        F: FnMut(&KeychainSecret) -> Result<String>,
    {
        let mut environment = self.environment.clone();
        for (name, secret) in &self.keychain_environment {
            let value = read_secret(secret).with_context(|| {
                format!(
                    "读取环境变量 {name} 对应的 Keychain 条目失败（service={:?}, account={:?}）",
                    secret.service, secret.account
                )
            })?;
            environment.insert(name.clone(), value);
        }
        Ok(environment)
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
        for name in self
            .codex
            .environment
            .keys()
            .chain(self.codex.keychain_environment.keys())
        {
            if !is_valid_environment_name(name) {
                bail!("非法 Codex 环境变量名 {name:?}");
            }
        }
        for (name, secret) in &self.codex.keychain_environment {
            if self.codex.environment.contains_key(name) {
                bail!("Codex 环境变量 {name:?} 不能同时配置明文和 Keychain 来源");
            }
            if secret.service.is_empty() || secret.account.is_empty() {
                bail!("Codex Keychain 环境变量 {name:?} 的 service 和 account 不能为空");
            }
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

fn is_valid_environment_name(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_uppercase() || (index > 0 && byte.is_ascii_digit())
        })
}

fn read_keychain_secret(secret: &KeychainSecret) -> Result<String> {
    let output = Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            &secret.service,
            "-a",
            &secret.account,
            "-w",
        ])
        .output()
        .context("启动 macOS security 命令失败")?;
    if !output.status.success() {
        bail!("macOS Keychain 未返回密码（状态：{}）", output.status);
    }
    let value = String::from_utf8(output.stdout).context("Keychain 密码不是有效 UTF-8")?;
    let value = value.trim_end_matches(['\r', '\n']).to_owned();
    if value.is_empty() {
        bail!("macOS Keychain 返回了空密码");
    }
    Ok(value)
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

    #[test]
    fn resolves_plain_and_keychain_codex_environment() {
        let mut codex = CodexConfig::default();
        codex
            .environment
            .insert("GITLAB_URL".into(), "https://gitlab.example.com".into());
        codex.keychain_environment.insert(
            "GITLAB_TOKEN".into(),
            KeychainSecret {
                service: "lark-codex-agent".into(),
                account: "gitlab-token".into(),
            },
        );

        let environment = codex
            .resolve_environment_with(|secret| {
                assert_eq!(secret.service, "lark-codex-agent");
                assert_eq!(secret.account, "gitlab-token");
                Ok("secret-from-keychain".into())
            })
            .unwrap();

        assert_eq!(environment["GITLAB_URL"], "https://gitlab.example.com");
        assert_eq!(environment["GITLAB_TOKEN"], "secret-from-keychain");
    }

    #[test]
    fn rejects_duplicate_plain_and_keychain_environment() {
        let dir = tempdir().unwrap();
        let mut codex = CodexConfig::default();
        codex
            .environment
            .insert("GITLAB_TOKEN".into(), "plain".into());
        codex.keychain_environment.insert(
            "GITLAB_TOKEN".into(),
            KeychainSecret {
                service: "lark-codex-agent".into(),
                account: "gitlab-token".into(),
            },
        );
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
            projects: HashMap::from([(
                "demo".into(),
                ProjectConfig {
                    path: dir.path().into(),
                    max_concurrent_tasks: 1,
                },
            )]),
        }
        .resolve();

        assert!(result.unwrap_err().to_string().contains("不能同时配置"));
    }
}
