use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    process::Stdio,
};

use anyhow::{Context, Result};
use tokio::process::{Child, Command};
use tracing::{info, warn};

pub struct InstanceGuard {
    _file: File,
}

impl InstanceGuard {
    pub fn acquire(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("agent.lock");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("打开实例锁失败：{}", path.display()))?;
        file.try_lock().with_context(|| {
            format!(
                "已有 lark-codex-agent 实例正在使用数据目录：{}",
                data_dir.display()
            )
        })?;
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        file.sync_data()?;
        Ok(Self { _file: file })
    }
}

pub struct SleepGuard {
    enabled: bool,
    child: Option<Child>,
}

impl SleepGuard {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            child: None,
        }
    }

    pub async fn sync(&mut self, has_active_tasks: bool) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            warn!(%status, "caffeinate 意外退出");
            self.child = None;
        }
        if has_active_tasks && self.child.is_none() {
            let child = Command::new("/usr/bin/caffeinate")
                .arg("-i")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("启动 caffeinate 失败")?;
            info!(pid = child.id(), "活跃任务已启用防睡眠");
            self.child = Some(child);
        } else if !has_active_tasks {
            self.stop().await?;
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.stop().await
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            child.start_kill()?;
            let _ = child.wait().await;
            info!("没有活跃任务，已释放防睡眠");
        }
        Ok(())
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.child.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn prevents_two_instances_for_the_same_data_directory() {
        let directory = tempdir().unwrap();
        let first = InstanceGuard::acquire(directory.path()).unwrap();
        assert!(InstanceGuard::acquire(directory.path()).is_err());
        drop(first);
        assert!(InstanceGuard::acquire(directory.path()).is_ok());
    }

    #[tokio::test]
    async fn disabled_sleep_guard_never_spawns_caffeinate() {
        let mut guard = SleepGuard::new(false);
        guard.sync(true).await.unwrap();
        assert!(!guard.is_running());
    }
}
