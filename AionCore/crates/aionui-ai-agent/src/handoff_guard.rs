//! Validate and read a handoff from the same open file used to determine its identity.

use std::collections::{HashMap, hash_map::Entry};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use aionui_api_types::ContextResetDiagnostic as Diagnostic;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_HANDOFF_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffTurnResult {
    Read,
    Unconfirmed,
    Failed(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetFileIdentity {
    Unix { device: u64, inode: u64 },
    Windows { volume_serial_number: u32, file_index: u64 },
}

/// Keep one registry per Core instance and share it across reset and retry requests.
#[derive(Debug, Default)]
pub struct HandoffFileOwnership(Mutex<HashMap<TargetFileIdentity, FileOwner>>);

#[derive(Debug)]
struct FileOwner {
    conversation_id: String,
    provisional: usize,
    committed: bool,
}

#[derive(Debug)]
pub struct HandoffFileReservation<'a> {
    ownership: &'a HandoffFileOwnership,
    conversation_id: &'a str,
    identity: TargetFileIdentity,
}

impl HandoffFileOwnership {
    pub fn restore(&self, conversation_id: &str, identity: TargetFileIdentity) -> Result<(), Diagnostic> {
        self.reserve(conversation_id, identity)?.commit(false);
        Ok(())
    }

    pub fn release_conversation(&self, conversation_id: &str) {
        self.0
            .lock()
            .expect("handoff ownership")
            .retain(|_, owner| owner.conversation_id != conversation_id);
    }

    fn reserve<'a>(
        &'a self,
        conversation_id: &'a str,
        identity: TargetFileIdentity,
    ) -> Result<HandoffFileReservation<'a>, Diagnostic> {
        let mut owners = self.0.lock().expect("handoff ownership");
        match owners.entry(identity) {
            Entry::Occupied(mut entry) if entry.get().conversation_id == conversation_id => {
                entry.get_mut().provisional += 1;
            }
            Entry::Occupied(_) => return Err(Diagnostic::HandoffFileOwnedByAnotherConversation),
            Entry::Vacant(entry) => {
                entry.insert(FileOwner {
                    conversation_id: conversation_id.to_owned(),
                    provisional: 1,
                    committed: false,
                });
            }
        }
        Ok(HandoffFileReservation {
            ownership: self,
            conversation_id,
            identity,
        })
    }
}

impl HandoffFileReservation<'_> {
    /// Call after the selected identity is persisted. The previous file is released atomically.
    pub fn commit_replacing_previous(self) {
        self.commit(true);
    }

    fn commit(self, replace_previous: bool) {
        let mut owners = self.ownership.0.lock().expect("handoff ownership");
        if let Some(owner) = owners.get_mut(&self.identity)
            && owner.conversation_id == self.conversation_id
        {
            owner.committed = true;
            if replace_previous {
                owners.retain(|identity, owner| {
                    *identity == self.identity || owner.conversation_id != self.conversation_id
                });
            }
        }
    }
}

impl Drop for HandoffFileReservation<'_> {
    fn drop(&mut self) {
        let mut owners = self.ownership.0.lock().expect("handoff ownership");
        if let Entry::Occupied(mut entry) = owners.entry(self.identity)
            && entry.get().conversation_id == self.conversation_id
            && entry.get().provisional > 0
        {
            let owner = entry.get_mut();
            owner.provisional -= 1;
            if owner.provisional == 0 && !owner.committed {
                entry.remove();
            }
        }
    }
}

pub enum HandoffPathScope<'a> {
    Team {
        caller_root: &'a Path,
        target_workspace: &'a Path,
        team_workspace: &'a Path,
    },
    ConversationWorkspace(&'a Path),
    /// The caller must be the owner authorizing this specific file.
    ConversationWithoutWorkspace {
        instance_data_dir: &'a Path,
        conversation_id: &'a str,
        ownership: &'a HandoffFileOwnership,
    },
}

pub struct VerifiedHandoffFile {
    pub canonical_path: PathBuf,
    pub requested_path: PathBuf,
    pub file_identity: TargetFileIdentity,
    pub content_utf8: String,
    pub sha256_hex: String,
}

impl VerifiedHandoffFile {
    /// Reopen the same approved path and check the identity and bytes from that handle.
    pub fn is_unchanged(&self) -> bool {
        self.matches_read_path(&self.canonical_path)
    }

    /// The caller has already matched the tool path to the approved spelling.
    pub fn matches_read_path(&self, path: &Path) -> bool {
        let check = || {
            let file = open_read_only(path)?;
            let (canonical, identity) = opened_file_details(&file, path)?;
            if canonical != self.canonical_path || identity != self.file_identity {
                return Ok(false);
            }
            let (_, hash) = read_contents(file)?;
            Ok::<_, Diagnostic>(hash == self.sha256_hex)
        };
        check() == Ok(true)
    }
}

impl std::fmt::Debug for VerifiedHandoffFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedHandoffFile")
            .field("canonical_path", &self.canonical_path)
            .field("file_identity", &self.file_identity)
            .field("sha256_hex", &self.sha256_hex)
            .finish_non_exhaustive()
    }
}

pub fn verify_handoff_file(path: &Path, scope: HandoffPathScope<'_>) -> Result<VerifiedHandoffFile, Diagnostic> {
    let (file, reservation) = reserve_handoff_file(path, scope)?;
    if let Some(reservation) = reservation {
        reservation.commit(false);
    }
    Ok(file)
}

pub fn reserve_handoff_file<'a>(
    path: &Path,
    scope: HandoffPathScope<'a>,
) -> Result<(VerifiedHandoffFile, Option<HandoffFileReservation<'a>>), Diagnostic> {
    if path.as_os_str().is_empty() {
        return Err(Diagnostic::HandoffPathUnavailable);
    }
    if path.components().any(|part| matches!(part, Component::ParentDir))
        || !path.is_absolute()
            && path
                .components()
                .any(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
    {
        return Err(Diagnostic::HandoffPathOutsideAllowedRoots);
    }

    let (base, additional_roots) = match &scope {
        HandoffPathScope::Team {
            caller_root,
            target_workspace,
            team_workspace,
        } => (team_workspace.to_path_buf(), vec![*caller_root, *target_workspace]),
        HandoffPathScope::ConversationWorkspace(workspace) => (workspace.to_path_buf(), vec![]),
        HandoffPathScope::ConversationWithoutWorkspace { instance_data_dir, .. } => {
            (instance_data_dir.join("tmp").join("handoffs"), vec![*instance_data_dir])
        }
    };

    let base_root = canonical_directory(&base)?;
    let mut roots = vec![base_root.clone()];
    for root in additional_roots {
        roots.push(canonical_directory(root)?);
    }
    if matches!(scope, HandoffPathScope::ConversationWithoutWorkspace { .. })
        && base_root != roots[1].join("tmp").join("handoffs")
    {
        return Err(Diagnostic::HandoffPathReparsePoint);
    }
    let relative = if path.is_absolute() {
        let base = std::path::absolute(&base).map_err(|_| Diagnostic::HandoffPathUnavailable)?;
        path.strip_prefix(&base)
            .or_else(|_| path.strip_prefix(&base_root))
            .map_err(|_| Diagnostic::HandoffPathOutsideAllowedRoots)?
    } else {
        path
    };
    reject_sensitive_path(relative)?;
    let requested = base_root.join(relative);
    let file = open_read_only(&requested)?;
    let (canonical_path, file_identity) = opened_file_details(&file, &requested)?;
    if roots
        .iter()
        .any(|root| canonical_path == *root || !canonical_path.starts_with(root))
    {
        return Err(Diagnostic::HandoffPathOutsideAllowedRoots);
    }
    let canonical_relative = canonical_path
        .strip_prefix(&base_root)
        .map_err(|_| Diagnostic::HandoffPathOutsideAllowedRoots)?;
    reject_sensitive_path(canonical_relative)?;
    if !matches!(scope, HandoffPathScope::Team { .. }) && !same_relative_path(relative, canonical_relative) {
        return Err(Diagnostic::HandoffPathReparsePoint);
    }
    let requested_path = std::path::absolute(base.join(relative)).map_err(|_| Diagnostic::HandoffPathUnavailable)?;

    let reservation = match scope {
        HandoffPathScope::ConversationWithoutWorkspace {
            conversation_id,
            ownership,
            ..
        } => Some(ownership.reserve(conversation_id, file_identity)?),
        _ => None,
    };
    let (content_utf8, sha256_hex) = read_contents(file)?;
    let verified = VerifiedHandoffFile {
        canonical_path,
        requested_path,
        file_identity,
        content_utf8,
        sha256_hex,
    };
    Ok((verified, reservation))
}

fn same_relative_path(left: &Path, right: &Path) -> bool {
    let mut right = right.components();
    left.components().filter(|part| *part != Component::CurDir).all(|left| {
        right.next().is_some_and(|right| {
            #[cfg(windows)]
            {
                left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
            }
            #[cfg(not(windows))]
            {
                left == right
            }
        })
    }) && right.next().is_none()
}

fn read_contents(file: File) -> Result<(String, String), Diagnostic> {
    let mut bytes = Vec::new();
    file.take(MAX_HANDOFF_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Diagnostic::HandoffPathUnavailable)?;
    if bytes.len() > MAX_HANDOFF_BYTES {
        return Err(Diagnostic::HandoffTooLarge);
    }
    let content = String::from_utf8(bytes).map_err(|_| Diagnostic::HandoffInvalidUtf8)?;
    let hash = hex::encode(Sha256::digest(content.as_bytes()));
    Ok((content, hash))
}

fn canonical_directory(path: &Path) -> Result<PathBuf, Diagnostic> {
    let root = path.canonicalize().map_err(|_| Diagnostic::HandoffPathUnavailable)?;
    if !root.is_dir() {
        return Err(Diagnostic::HandoffPathUnavailable);
    }
    Ok(root)
}

fn reject_sensitive_path(path: &Path) -> Result<(), Diagnostic> {
    for part in path.components() {
        let Component::Normal(name) = part else { continue };
        let display = name.to_string_lossy();
        let name = display.trim_end_matches([' ', '.']).to_ascii_lowercase();
        if name == ".env"
            || name.starts_with(".env.")
            || ["local", ".git", ".ssh", ".aws", ".gnupg"].contains(&name.as_str())
            || [".pem", ".key", ".pfx", ".p12"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
            || ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            || ["credentials", "credentials.json", "secrets.json", ".netrc", ".npmrc"].contains(&name.as_str())
            || cfg!(windows) && display.contains(':')
        {
            return Err(Diagnostic::HandoffSensitivePath);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn open_read_only(path: &Path) -> Result<File, Diagnostic> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};

    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|_| Diagnostic::HandoffPathUnavailable)
}

#[cfg(windows)]
fn opened_file_details(file: &File, _: &Path) -> Result<(PathBuf, TargetFileIdentity), Diagnostic> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_TYPE_DISK,
        GetFileInformationByHandle, GetFileType, GetFinalPathNameByHandleW,
    };

    let handle = file.as_raw_handle();
    // SAFETY: the File owns a live handle for the duration of these calls, and
    // the output buffers are writable for the reported number of elements.
    unsafe {
        if GetFileType(handle) != FILE_TYPE_DISK {
            return Err(Diagnostic::HandoffNotRegularFile);
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(Diagnostic::HandoffPathUnavailable);
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Diagnostic::HandoffPathReparsePoint);
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(Diagnostic::HandoffNotRegularFile);
        }
        if info.nNumberOfLinks > 1 {
            return Err(Diagnostic::HandoffMultipleLinks);
        }
        let size = GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, 0);
        if size == 0 {
            return Err(Diagnostic::HandoffPathUnavailable);
        }
        let mut buffer = vec![0u16; size as usize];
        let written = GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), size, 0);
        if written == 0 || written >= size {
            return Err(Diagnostic::HandoffPathUnavailable);
        }
        let path = std::ffi::OsString::from_wide(&buffer[..written as usize]);
        let file_index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((
            PathBuf::from(path),
            TargetFileIdentity::Windows {
                volume_serial_number: info.dwVolumeSerialNumber,
                file_index,
            },
        ))
    }
}

#[cfg(unix)]
fn open_read_only(path: &Path) -> Result<File, Diagnostic> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) => Diagnostic::HandoffPathReparsePoint,
            _ => Diagnostic::HandoffPathUnavailable,
        })
}

#[cfg(unix)]
fn opened_file_details(file: &File, requested: &Path) -> Result<(PathBuf, TargetFileIdentity), Diagnostic> {
    use std::os::unix::fs::MetadataExt;

    let meta = file.metadata().map_err(|_| Diagnostic::HandoffPathUnavailable)?;
    if !meta.is_file() {
        return Err(Diagnostic::HandoffNotRegularFile);
    }
    if meta.nlink() > 1 {
        return Err(Diagnostic::HandoffMultipleLinks);
    }
    let canonical_path = unix_opened_path(file, requested).map_err(|_| Diagnostic::HandoffPathUnavailable)?;
    let named = canonical_path
        .symlink_metadata()
        .map_err(|_| Diagnostic::HandoffPathUnavailable)?;
    if !named.is_file() || (named.dev(), named.ino()) != (meta.dev(), meta.ino()) {
        return Err(Diagnostic::HandoffPathReparsePoint);
    }
    Ok((
        canonical_path,
        TargetFileIdentity::Unix {
            device: meta.dev(),
            inode: meta.ino(),
        },
    ))
}

#[cfg(target_os = "linux")]
fn unix_opened_path(file: &File, _: &Path) -> std::io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn unix_opened_path(file: &File, _: &Path) -> std::io::Result<PathBuf> {
    use std::ffi::CStr;
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
    let mut path: [libc::c_char; libc::MAXPATHLEN as usize] = [0; libc::MAXPATHLEN as usize];
    // SAFETY: F_GETPATH writes a NUL-terminated path into a MAXPATHLEN buffer.
    unsafe {
        if libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let name = std::ffi::OsStr::from_bytes(CStr::from_ptr(path.as_ptr()).to_bytes());
        Ok(PathBuf::from(name))
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_opened_path(_: &File, requested: &Path) -> std::io::Result<PathBuf> {
    // opened_file_details checks that this name still points to the open inode.
    requested.canonicalize()
}

/// Use the exact rules and role prompt that will be passed to the new runtime.
/// An empty, successfully loaded component is valid; None is a load failure.
pub fn rules_snapshot_sha256(rules: Option<&[u8]>, role_prompt: Option<&[u8]>) -> Result<String, Diagnostic> {
    let mut digest = Sha256::new();
    for bytes in [rules, role_prompt] {
        let bytes = bytes.ok_or(Diagnostic::GuardFailedRulesUnavailable)?;
        std::str::from_utf8(bytes).map_err(|_| Diagnostic::GuardFailedRulesUnavailable)?;
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    Ok(hex::encode(digest.finalize()))
}

pub fn verify_rules_snapshot(
    expected_sha256: &str,
    rules: Option<&[u8]>,
    role_prompt: Option<&[u8]>,
) -> Result<(), Diagnostic> {
    if rules_snapshot_sha256(rules, role_prompt)? == expected_sha256 {
        Ok(())
    } else {
        Err(Diagnostic::GuardFailedRulesChanged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_handoff_requires_all_three_roots_and_hashes_opened_bytes() {
        let root = tempfile::tempdir().unwrap();
        let team = root.path().join("team");
        let scratch = team.join(".scratch");
        let outside = root.path().join("other");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(scratch.join("handoff.md"), "abc").unwrap();
        std::fs::write(team.join("outside-seat.md"), "abc").unwrap();
        std::fs::write(outside.join("handoff.md"), "abc").unwrap();
        let scope = || HandoffPathScope::Team {
            caller_root: root.path(),
            target_workspace: &scratch,
            team_workspace: &team,
        };
        let path = scratch.join("handoff.md");
        let handoff = verify_handoff_file(Path::new(".scratch/handoff.md"), scope()).unwrap();
        assert_eq!(handoff.canonical_path, path.canonicalize().unwrap());
        assert_eq!(handoff.content_utf8, "abc");
        assert_eq!(
            handoff.sha256_hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            verify_handoff_file(&path, scope()).unwrap().file_identity,
            handoff.file_identity
        );
        for path in [
            outside.join("handoff.md"),
            team.join("outside-seat.md"),
            PathBuf::from("../other/handoff.md"),
        ] {
            assert_eq!(
                verify_handoff_file(&path, scope()).unwrap_err(),
                Diagnostic::HandoffPathOutsideAllowedRoots
            );
        }
        let restricted = HandoffPathScope::Team {
            caller_root: &outside,
            target_workspace: &scratch,
            team_workspace: &team,
        };
        assert_eq!(
            verify_handoff_file(&path, restricted).unwrap_err(),
            Diagnostic::HandoffPathOutsideAllowedRoots
        );
    }

    #[test]
    fn handoff_rejects_sensitive_non_regular_oversize_and_non_utf8_files() {
        let workspace = tempfile::tempdir().unwrap();
        let scope = || HandoffPathScope::ConversationWorkspace(workspace.path());
        for name in [
            ".env",
            ".ENV.prod",
            "local/note.md",
            ".git/note.md",
            "token.pem",
            "id_rsa.pub",
            "credentials.json",
        ] {
            let path = workspace.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "private").unwrap();
            assert_eq!(
                verify_handoff_file(Path::new(name), scope()).unwrap_err(),
                Diagnostic::HandoffSensitivePath
            );
        }
        std::fs::create_dir(workspace.path().join("dir")).unwrap();
        assert_eq!(
            verify_handoff_file(Path::new("dir"), scope()).unwrap_err(),
            Diagnostic::HandoffNotRegularFile
        );
        std::fs::write(workspace.path().join("bad.md"), [0xff]).unwrap();
        assert_eq!(
            verify_handoff_file(Path::new("bad.md"), scope()).unwrap_err(),
            Diagnostic::HandoffInvalidUtf8
        );
        File::create(workspace.path().join("large.md"))
            .unwrap()
            .set_len(MAX_HANDOFF_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            verify_handoff_file(Path::new("large.md"), scope()).unwrap_err(),
            Diagnostic::HandoffTooLarge
        );
    }

    #[test]
    fn handoff_symlink_escape_is_blocked_at_the_handle() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("note.md"), "outside").unwrap();
        let dir_link = workspace.join("dir-link");
        let file_link = workspace.join("file-link");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, dir_link).unwrap();
            std::os::unix::fs::symlink(outside.join("note.md"), file_link).unwrap();
        }
        #[cfg(windows)]
        {
            if let Err(error) = std::os::windows::fs::symlink_dir(&outside, dir_link) {
                assert_eq!(error.raw_os_error(), Some(1314), "unexpected symlink fixture failure");
                eprintln!("Windows did not grant permission to create test symlinks");
                return;
            }
            std::os::windows::fs::symlink_file(outside.join("note.md"), file_link).unwrap();
        }
        let scope = || HandoffPathScope::ConversationWorkspace(&workspace);
        assert_eq!(
            verify_handoff_file(Path::new("dir-link/note.md"), scope()).unwrap_err(),
            Diagnostic::HandoffPathOutsideAllowedRoots
        );
        assert_eq!(
            verify_handoff_file(Path::new("file-link"), scope()).unwrap_err(),
            Diagnostic::HandoffPathReparsePoint
        );
    }

    #[test]
    fn no_workspace_handoff_ownership_follows_file_identity_across_aliases() {
        let instance = tempfile::tempdir().unwrap();
        let handoffs = instance.path().join("tmp/handoffs");
        std::fs::create_dir_all(&handoffs).unwrap();
        std::fs::write(handoffs.join("original.md"), "handoff").unwrap();
        let ownership = HandoffFileOwnership::default();
        let scope = |conversation_id| HandoffPathScope::ConversationWithoutWorkspace {
            instance_data_dir: instance.path(),
            conversation_id,
            ownership: &ownership,
        };
        let original = verify_handoff_file(Path::new("original.md"), scope("A")).unwrap();
        let path_alias = handoffs.join("original.md");
        let alias = verify_handoff_file(&path_alias, scope("A")).unwrap();
        assert_eq!(original.file_identity, alias.file_identity);
        assert_eq!(
            verify_handoff_file(&path_alias, scope("B")).unwrap_err(),
            Diagnostic::HandoffFileOwnedByAnotherConversation
        );
        std::fs::write(instance.path().join("outside.md"), "outside").unwrap();
        assert_eq!(
            verify_handoff_file(&instance.path().join("outside.md"), scope("A")).unwrap_err(),
            Diagnostic::HandoffPathOutsideAllowedRoots
        );
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn handoff_hard_links_are_rejected_in_all_authorized_scopes() {
        let instance = tempfile::tempdir().unwrap();
        let workspace = instance.path().join("tmp/handoffs");
        std::fs::create_dir_all(&workspace).unwrap();
        let restricted = instance.path().join(".env");
        std::fs::write(&restricted, "restricted-fixture").unwrap();
        std::fs::hard_link(&restricted, workspace.join("alias.md")).unwrap();
        let ownership = HandoffFileOwnership::default();
        for scope in [
            HandoffPathScope::Team {
                caller_root: &workspace,
                target_workspace: &workspace,
                team_workspace: &workspace,
            },
            HandoffPathScope::ConversationWorkspace(&workspace),
            HandoffPathScope::ConversationWithoutWorkspace {
                instance_data_dir: instance.path(),
                conversation_id: "A",
                ownership: &ownership,
            },
        ] {
            assert_eq!(
                verify_handoff_file(Path::new("alias.md"), scope).unwrap_err(),
                Diagnostic::HandoffMultipleLinks
            );
        }
    }

    #[test]
    fn handoff_reservation_rolls_back_or_replaces_the_previous_file() {
        let instance = tempfile::tempdir().unwrap();
        let handoffs = instance.path().join("tmp/handoffs");
        std::fs::create_dir_all(&handoffs).unwrap();
        for name in ["original.md", "replacement.md"] {
            std::fs::write(handoffs.join(name), "handoff").unwrap();
        }
        let original = Path::new("original.md");
        let replacement = Path::new("replacement.md");
        let ownership = HandoffFileOwnership::default();
        let scope = |conversation_id| HandoffPathScope::ConversationWithoutWorkspace {
            instance_data_dir: instance.path(),
            conversation_id,
            ownership: &ownership,
        };
        verify_handoff_file(original, scope("A")).unwrap();
        let (_, candidate) = reserve_handoff_file(replacement, scope("A")).unwrap();
        assert_eq!(
            reserve_handoff_file(replacement, scope("B")).unwrap_err(),
            Diagnostic::HandoffFileOwnedByAnotherConversation
        );
        drop(candidate);
        assert_eq!(
            reserve_handoff_file(original, scope("B")).unwrap_err(),
            Diagnostic::HandoffFileOwnedByAnotherConversation
        );
        assert!(reserve_handoff_file(replacement, scope("B")).is_ok());
        let (_, candidate) = reserve_handoff_file(replacement, scope("A")).unwrap();
        candidate.unwrap().commit_replacing_previous();
        assert!(verify_handoff_file(original, scope("B")).is_ok());
        assert_eq!(
            verify_handoff_file(replacement, scope("B")).unwrap_err(),
            Diagnostic::HandoffFileOwnedByAnotherConversation
        );
    }

    #[test]
    fn rules_snapshot_detects_missing_corrupt_and_changed_inputs() {
        let hash = rules_snapshot_sha256(Some(b"ab"), Some(b"c")).unwrap();
        assert_eq!(hash.len(), 64);
        verify_rules_snapshot(&hash, Some(b"ab"), Some(b"c")).unwrap();
        assert_eq!(
            verify_rules_snapshot(&hash, Some(b"a"), Some(b"bc")),
            Err(Diagnostic::GuardFailedRulesChanged)
        );
        assert_eq!(
            verify_rules_snapshot(&hash, None, Some(b"c")),
            Err(Diagnostic::GuardFailedRulesUnavailable)
        );
        assert_eq!(
            verify_rules_snapshot(&hash, Some(&[0xff]), Some(b"c")),
            Err(Diagnostic::GuardFailedRulesUnavailable)
        );
    }
}
