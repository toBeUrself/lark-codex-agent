use std::{
    collections::HashSet,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, bail};

use crate::config::{Config, default_config_path};

pub const LABEL: &str = "com.local.lark-codex-agent";

#[derive(Debug, Clone)]
pub struct ServicePaths {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub binary: PathBuf,
    pub config: PathBuf,
    pub plist: PathBuf,
    pub stdout_log: PathBuf,
    pub stderr_log: PathBuf,
}

impl ServicePaths {
    pub fn discover() -> Result<Self> {
        let home = dirs::home_dir().context("无法确定当前用户主目录")?;
        let data_dir = default_config_path()
            .parent()
            .context("无法确定应用数据目录")?
            .to_path_buf();
        let log_dir = home.join("Library/Logs/lark-codex-agent");
        Ok(Self {
            binary: data_dir.join("bin/lark-codex-agent"),
            config: data_dir.join("config.toml"),
            plist: home
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
            stdout_log: log_dir.join("launcher.log"),
            stderr_log: log_dir.join("launcher.error.log"),
            log_dir,
            data_dir,
        })
    }
}

pub fn install(config_source: &Path, start_now: bool) -> Result<ServicePaths> {
    let config = Config::load(config_source)?;
    let paths = ServicePaths::discover()?;
    if is_loaded()? {
        run_launchctl(["bootout", &service_target()?])?;
    }
    rotate_file(&paths.stdout_log, 5 * 1024 * 1024, 3)?;
    rotate_file(&paths.stderr_log, 5 * 1024 * 1024, 3)?;
    let current_exe = std::env::current_exe()
        .context("无法确定当前可执行文件")?
        .canonicalize()
        .context("无法解析当前可执行文件")?;

    fs::create_dir_all(paths.binary.parent().context("安装目录无效")?)?;
    fs::create_dir_all(paths.plist.parent().context("LaunchAgents 目录无效")?)?;
    fs::create_dir_all(paths.stdout_log.parent().context("日志目录无效")?)?;

    copy_if_different(&current_exe, &paths.binary)?;
    fs::set_permissions(&paths.binary, fs::Permissions::from_mode(0o755))?;

    let config_source = config_source
        .canonicalize()
        .with_context(|| format!("无法解析配置路径：{}", config_source.display()))?;
    copy_if_different(&config_source, &paths.config)?;
    fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o600))?;

    let service_path = build_service_path(&config.raw.codex.command, &config.raw.lark.command)?;
    let plist = render_plist(&paths, &service_path);
    let temporary_plist = paths.plist.with_extension("plist.tmp");
    fs::write(&temporary_plist, plist)
        .with_context(|| format!("写入 LaunchAgent 失败：{}", temporary_plist.display()))?;
    fs::set_permissions(&temporary_plist, fs::Permissions::from_mode(0o644))?;
    fs::rename(&temporary_plist, &paths.plist)
        .with_context(|| format!("安装 LaunchAgent 失败：{}", paths.plist.display()))?;

    if start_now {
        start()?;
    }
    Ok(paths)
}

pub fn uninstall() -> Result<ServicePaths> {
    let paths = ServicePaths::discover()?;
    if is_loaded()? {
        run_launchctl(["bootout", &service_target()?])?;
    }
    remove_if_exists(&paths.plist)?;
    remove_if_exists(&paths.binary)?;
    Ok(paths)
}

pub fn start() -> Result<()> {
    let paths = ServicePaths::discover()?;
    if !paths.plist.is_file() {
        bail!(
            "LaunchAgent 尚未安装：{}；请先运行 install",
            paths.plist.display()
        );
    }
    if !is_loaded()? {
        let domain = user_domain()?;
        let plist = paths.plist.to_string_lossy().into_owned();
        run_launchctl(["bootstrap", &domain, &plist])?;
    }
    run_launchctl(["kickstart", "-k", &service_target()?])?;
    Ok(())
}

pub fn stop() -> Result<()> {
    if is_loaded()? {
        run_launchctl(["bootout", &service_target()?])?;
    }
    Ok(())
}

pub fn is_loaded() -> Result<bool> {
    let output = launchctl_output(["list", LABEL])?;
    Ok(output.status.success())
}

pub fn status_text() -> Result<String> {
    let paths = ServicePaths::discover()?;
    let output = launchctl_output(["list", LABEL])?;
    let state = if output.status.success() {
        let details = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        format!("已加载\n{details}")
    } else if paths.plist.is_file() {
        "已安装但未加载".to_owned()
    } else {
        "未安装".to_owned()
    };
    let mut text = format!(
        "服务：{LABEL}\n状态：{state}\n配置：{}\n应用日志：{}\n启动错误：{}",
        paths.config.display(),
        paths.log_dir.display(),
        paths.stderr_log.display()
    );
    if let Ok(config) = Config::load(&paths.config) {
        let database = config.raw.runtime.data_dir.join("agent.db");
        if database.is_file()
            && let Ok(store) = crate::store::Store::open(&database)
            && let Ok(counts) = store.task_status_counts()
            && !counts.is_empty()
        {
            let summary = counts
                .into_iter()
                .map(|(status, count)| format!("{status}={count}"))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!("\n任务统计：{summary}"));
        }
    }
    if let Some(error) = last_nonempty_line(&paths.stderr_log)? {
        text.push_str(&format!("\n最近启动错误：{error}"));
    }
    Ok(text)
}

fn copy_if_different(source: &Path, destination: &Path) -> Result<()> {
    if destination.exists()
        && source.canonicalize().ok().as_ref() == destination.canonicalize().ok().as_ref()
    {
        return Ok(());
    }
    fs::copy(source, destination).with_context(|| {
        format!(
            "复制文件失败：{} -> {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("删除文件失败：{}", path.display()))?;
    }
    Ok(())
}

fn rotate_file(path: &Path, max_bytes: u64, backups: usize) -> Result<()> {
    if backups == 0 || !path.is_file() || fs::metadata(path)?.len() < max_bytes {
        return Ok(());
    }
    let oldest = path.with_extension(format!(
        "{}.{}",
        path.extension()
            .and_then(|value| value.to_str())
            .unwrap_or("log"),
        backups
    ));
    remove_if_exists(&oldest)?;
    for index in (1..backups).rev() {
        let source = numbered_log_path(path, index);
        if source.exists() {
            fs::rename(&source, numbered_log_path(path, index + 1))?;
        }
    }
    fs::rename(path, numbered_log_path(path, 1))?;
    Ok(())
}

fn numbered_log_path(path: &Path, index: usize) -> PathBuf {
    path.with_extension(format!(
        "{}.{}",
        path.extension()
            .and_then(|value| value.to_str())
            .unwrap_or("log"),
        index
    ))
}

fn last_nonempty_line(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let content = fs::read_to_string(path)?;
    Ok(content
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(500).collect()))
}

fn user_domain() -> Result<String> {
    Ok(format!("gui/{}", user_id()?))
}

fn service_target() -> Result<String> {
    Ok(format!("{}/{LABEL}", user_domain()?))
}

fn user_id() -> Result<String> {
    let output = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .context("执行 id -u 失败")?;
    if !output.status.success() {
        bail!("id -u 返回失败：{}", output.status);
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn run_launchctl<const N: usize>(args: [&str; N]) -> Result<()> {
    let output = launchctl_output(args)?;
    if !output.status.success() {
        bail!(
            "launchctl 执行失败（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn launchctl_output<const N: usize>(args: [&str; N]) -> Result<Output> {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context("启动 launchctl 失败")
}

fn build_service_path(codex_command: &Path, lark_command: &Path) -> Result<String> {
    let mut entries = Vec::new();
    for command in [codex_command, lark_command] {
        if let Some(parent) = command.parent()
            && !parent.as_os_str().is_empty()
        {
            entries.push(parent.to_path_buf());
        }
    }
    if let Some(current_path) = env::var_os("PATH") {
        entries.extend(env::split_paths(&current_path));
    }
    entries.extend(
        [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .map(PathBuf::from),
    );
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.clone()));
    Ok(env::join_paths(entries)
        .context("无法生成 LaunchAgent PATH")?
        .to_string_lossy()
        .into_owned())
}

fn render_plist(paths: &ServicePaths, service_path: &str) -> String {
    let binary = xml_escape(&paths.binary.to_string_lossy());
    let config = xml_escape(&paths.config.to_string_lossy());
    let working_directory = xml_escape(&paths.data_dir.to_string_lossy());
    let stdout_log = xml_escape(&paths.stdout_log.to_string_lossy());
    let stderr_log = xml_escape(&paths.stderr_log.to_string_lossy());
    let log_dir = xml_escape(&paths.log_dir.to_string_lossy());
    let service_path = xml_escape(service_path);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{binary}</string>
        <string>run</string>
        <string>--config</string>
        <string>{config}</string>
        <string>--log-dir</string>
        <string>{log_dir}</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{working_directory}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{service_path}</string>
        <key>RUST_LOG</key>
        <string>info</string>
        <key>NO_COLOR</key>
        <string>1</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_required_launchd_settings_and_escaped_paths() {
        let paths = ServicePaths {
            data_dir: "/tmp/a&b".into(),
            log_dir: "/tmp/a&b/logs".into(),
            binary: "/tmp/a&b/agent".into(),
            config: "/tmp/a&b/config.toml".into(),
            plist: "/tmp/agent.plist".into(),
            stdout_log: "/tmp/a&b/out.log".into(),
            stderr_log: "/tmp/a&b/err.log".into(),
        };
        let plist = render_plist(&paths, "/tmp/a&b/bin:/usr/bin");
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(plist.contains("<key>NO_COLOR</key>"));
        assert!(plist.contains("/tmp/a&amp;b/agent"));
        assert!(plist.contains("/tmp/a&amp;b/bin:/usr/bin"));
        assert!(!plist.contains("/tmp/a&b/agent"));
    }

    #[test]
    fn service_path_includes_configured_command_directories() {
        let path = build_service_path(
            Path::new("/custom/codex/bin/codex"),
            Path::new("/custom/lark/bin/lark-cli"),
        )
        .unwrap();
        let entries: Vec<_> = env::split_paths(&path).collect();
        assert_eq!(entries[0], PathBuf::from("/custom/codex/bin"));
        assert_eq!(entries[1], PathBuf::from("/custom/lark/bin"));
        assert!(entries.contains(&PathBuf::from("/usr/bin")));
    }

    #[test]
    fn rotates_large_launcher_logs() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("launcher.error.log");
        fs::write(&log, "first\n").unwrap();
        rotate_file(&log, 1, 2).unwrap();
        assert!(!log.exists());
        assert_eq!(
            fs::read_to_string(numbered_log_path(&log, 1)).unwrap(),
            "first\n"
        );
    }
}
