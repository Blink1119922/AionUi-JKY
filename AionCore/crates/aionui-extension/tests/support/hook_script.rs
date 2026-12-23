use std::path::Path;

pub fn write_hook(dir: &Path, name: &str, unix: &str, windows: &str) -> String {
    let (suffix, body) = if cfg!(windows) {
        ("ps1", windows.to_owned())
    } else {
        ("sh", format!("#!/bin/sh\n{unix}\n"))
    };
    let relative = format!("{name}.{suffix}");
    let path = dir.join(&relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    relative
}
