use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(super) struct PrivateMcpConfig {
    dir: PathBuf,
    path: PathBuf,
    file: Option<File>,
}

impl PrivateMcpConfig {
    pub(super) fn create(json: &str) -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("aionui-mcp-{}", uuid::Uuid::new_v4()));
        let builder = DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&dir)?;
        let mut config = Self {
            path: dir.join("servers.json"),
            dir,
            file: None,
        };
        aionui_process::restrict_path_to_current_user(&config.dir)?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        config.file = Some(options.open(config.path())?);
        aionui_process::restrict_path_to_current_user(config.path())?;
        let file = config.file.as_mut().expect("exclusive file");
        file.write_all(json.as_bytes())?;
        file.flush()?;
        Ok(config)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateMcpConfig {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.set_len(0);
        }
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}
