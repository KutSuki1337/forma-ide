//! A local, single-file review broker for proposed text edits. The caller selects
//! the scope; a proposal cannot select another target, obtain a shell, or use a network.
mod path;
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use path::{id, new_file, open_read, read_bounded, state_dir, sync_dir, Target};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::{self, Write},
    ops::Range,
    path::Path,
};

pub const MAX_FILE: usize = 1024 * 1024;
pub const MAX_HUNK: usize = 4096;
type Id = (u64, u64);
type Hash = [u8; 32];
pub type Result<T> = std::result::Result<T, ReviewError>;
#[derive(Debug)]
pub enum ReviewError {
    Invalid(&'static str),
    Io(io::ErrorKind),
    AfterPublish,
}
fn err(s: &'static str) -> ReviewError {
    ReviewError::Invalid(s)
}
impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self { Self::Invalid(s)=>f.write_str(s),Self::Io(e)=>write!(f,"local file operation failed: {e}"),Self::AfterPublish=>f.write_str("file was replaced; final durability/cleanup unconfirmed; inspect it and retain the private checkpoint")}
    }
}
impl std::error::Error for ReviewError {}
impl From<io::Error> for ReviewError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}
fn digest(b: &[u8]) -> Hash {
    Sha256::digest(b).into()
}
fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(2 * b.len());
    for x in b {
        write!(s, "{x:02x}").expect("writing to String");
    }
    s
}
fn nonce() -> Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|_| err("cannot generate a fresh review challenge"))?;
    Ok(hex(&b))
}

fn text_ok(bytes: &[u8]) -> Result<&str> {
    let text = std::str::from_utf8(bytes).map_err(|_| err("only UTF-8 text is supported"))?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(err("binary or control data excluded"));
    }
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let compact = lower
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>();
        let hints = [
            "password",
            "passwd",
            "credential",
            "secret",
            "accesstoken",
            "refreshtoken",
            "apikey",
            "accesskey",
            "privatekey",
            "authorization",
            "setcookie",
            "sessionid",
            "connectionstring",
        ];
        let assignments = (line.contains(['=', ':'])
            && (hints.iter().any(|n| compact.contains(n))
                || lower.contains("token")
                || lower.contains("cookie")))
            || lower.contains("bearer ")
            || lower.contains("basic ");
        if assignments
            || compact.contains("privatekey")
            || (lower.contains("://") && lower.contains('@'))
            || ["sk-", "ghp_", "github_pat_", "xoxb-", "akia"]
                .iter()
                .any(|prefix| lower.contains(prefix))
        {
            return Err(err(
                "possible credential material excluded; nothing is displayed or recorded",
            ));
        }
    }
    Ok(text)
}

struct Image {
    bytes: Vec<u8>,
    id: Id,
}
struct Checkpoint {
    key: Hash,
    before: Hash,
    after: Hash,
    post_id: Id,
    start: usize,
    new_len: usize,
    old: Vec<u8>,
}
impl Checkpoint {
    fn serialize(&self) -> Vec<u8> {
        let mut b = b"FRVW0001".to_vec();
        b.extend(self.key);
        b.extend(self.before);
        b.extend(self.after);
        b.extend(self.post_id.0.to_le_bytes());
        b.extend(self.post_id.1.to_le_bytes());
        for n in [self.start, self.new_len, self.old.len()] {
            b.extend((n as u32).to_le_bytes());
        }
        b.extend(&self.old);
        let sum = digest(&b);
        b.extend(sum);
        b
    }
    fn parse(data: &[u8], expected_key: Hash) -> Result<Self> {
        const HEADER: usize = 132;
        if data.len() < HEADER + 32
            || data.len() > HEADER + MAX_HUNK + 32
            || &data[..8] != b"FRVW0001"
            || data[8..40] != expected_key
            || digest(&data[..data.len() - 32]) != data[data.len() - 32..]
        {
            return Err(err("checkpoint is invalid; source left untouched"));
        }
        let u64_at = |i| u64::from_le_bytes(data[i..i + 8].try_into().expect("validated header"));
        let u32_at =
            |i| u32::from_le_bytes(data[i..i + 4].try_into().expect("validated header")) as usize;
        let start = u32_at(120);
        let new_len = u32_at(124);
        let old_len = u32_at(128);
        if start > MAX_FILE
            || new_len > MAX_HUNK
            || old_len > MAX_HUNK
            || data.len() != HEADER + old_len + 32
        {
            return Err(err("invalid checkpoint ranges"));
        }
        let old = data[HEADER..HEADER + old_len].to_vec();
        text_ok(&old)?;
        Ok(Self {
            key: expected_key,
            before: data[40..72].try_into().expect("validated header"),
            after: data[72..104].try_into().expect("validated header"),
            post_id: (u64_at(104), u64_at(112)),
            start,
            new_len,
            old,
        })
    }
}

struct Temp<'a> {
    dir: &'a Dir,
    name: String,
    live: bool,
}
impl Drop for Temp<'_> {
    fn drop(&mut self) {
        if self.live {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}
fn fresh_temp(dir: &Dir) -> Result<(Temp<'_>, cap_std::fs::File)> {
    let name = format!(".forma-review-{}.tmp", nonce()?);
    let f = new_file(dir, &name)?;
    Ok((
        Temp {
            dir,
            name,
            live: true,
        },
        f,
    ))
}
fn checkpoint_name(key: &Hash) -> String {
    format!("{}.undo", hex(key))
}
fn lock(state: &Dir, key: &Hash) -> Result<std::fs::File> {
    let name = format!("{}.lock", hex(key));
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = state.open_with(name, &opts)?;
    check_private_file(&file)?;
    let file = file.into_std();
    file.try_lock()
        .map_err(|_| err("another review operation is active"))?;
    Ok(file)
}
fn check_private_file(f: &cap_std::fs::File) -> Result<()> {
    use cap_fs_ext::MetadataExt;
    let m = f.metadata()?;
    if !m.is_file() || m.nlink() != 1 {
        return Err(err("invalid private state file"));
    }
    #[cfg(unix)]
    {
        use cap_std::fs::{MetadataExt as UnixMetadata, PermissionsExt};
        if m.permissions().mode() & 0o077 != 0
            || UnixMetadata::uid(&m) != rustix::process::geteuid().as_raw()
        {
            return Err(err("private state file permissions refused"));
        }
    }
    Ok(())
}
fn load_record(state: &Dir, key: Hash) -> Result<Vec<u8>> {
    let f = open_read(state, &checkpoint_name(&key))?;
    check_private_file(&f)?;
    let b = read_bounded(f, MAX_HUNK + 164)?;
    Checkpoint::parse(&b, key)?;
    Ok(b)
}
fn store_record(state: &Dir, r: &Checkpoint) -> Result<()> {
    // Exclusive create: never destroy another unreviewed undo checkpoint. A crash
    // before fsync may leave an incomplete journal but cannot have published the edit.
    let mut f = new_file(state, &checkpoint_name(&r.key)).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            err("an undo checkpoint already exists; resolve it first")
        } else {
            e.into()
        }
    })?;
    f.write_all(&r.serialize())?;
    f.sync_all()?;
    drop(f);
    sync_dir(state)?;
    Ok(())
}

/// Review is deliberately not Clone or Debug. A fresh, one-use host challenge
/// is required after rendering this exact selected hunk and these hashes.
pub struct Review {
    target: Target,
    before: Image,
    after: Vec<u8>,
    range: Range<usize>,
    added: String,
    proof: String,
    undo_record: Option<Hash>,
}
impl Review {
    pub fn edit(
        workspace: &Path,
        relative: &Path,
        range: Range<usize>,
        replacement: &str,
    ) -> Result<Self> {
        let target = Target::select(workspace, relative)?;
        let (bytes, id, _) = target.read()?;
        Self::prepare(target, Image { bytes, id }, range, replacement, None)
    }
    pub fn rollback(workspace: &Path, relative: &Path, state_path: &Path) -> Result<Self> {
        let target = Target::select(workspace, relative)?;
        let state = state_dir(state_path, &target.root)?;
        let bytes = load_record(&state, target.key)?;
        let r = Checkpoint::parse(&bytes, target.key)?;
        let (current, id, _) = target.read()?;
        if id != r.post_id || digest(&current) != r.after {
            return Err(err(
                "changed since apply: rollback refused; manual edits and checkpoint preserved",
            ));
        }
        let review = Self::prepare(
            target,
            Image { bytes: current, id },
            r.start..r.start + r.new_len,
            text_ok(&r.old)?,
            Some(digest(&bytes)),
        )?;
        if digest(&review.after) != r.before {
            return Err(err("rollback baseline does not match checkpoint"));
        }
        Ok(review)
    }
    fn prepare(
        target: Target,
        before: Image,
        range: Range<usize>,
        added: &str,
        undo_record: Option<Hash>,
    ) -> Result<Self> {
        let original = text_ok(&before.bytes)?;
        text_ok(added.as_bytes())?;
        let slice = original
            .get(range.clone())
            .ok_or(err("range is outside UTF-8 character boundaries"))?;
        if slice == added {
            return Err(err("proposal makes no change"));
        }
        if slice.len() > MAX_HUNK
            || added.len() > MAX_HUNK
            || original.len() - slice.len() + added.len() > MAX_FILE
        {
            return Err(err("file or hunk exceeds review limits"));
        }
        if original.starts_with('\u{feff}') && range.start < 3 {
            return Err(err("cannot split or replace the UTF-8 BOM"));
        }
        let split_crlf = |i: usize| i > 0 && original.as_bytes().get(i - 1..=i) == Some(b"\r\n");
        if split_crlf(range.start) || split_crlf(range.end) {
            return Err(err("cannot split a CRLF pair"));
        }
        let mut after = Vec::with_capacity(original.len() - slice.len() + added.len());
        after.extend(&before.bytes[..range.start]);
        after.extend(added.as_bytes());
        after.extend(&before.bytes[range.end..]);
        text_ok(&after)?;
        let action = if undo_record.is_some() {
            "rollback"
        } else {
            "apply"
        };
        let proof = format!("{action} {}", nonce()?);
        Ok(Self {
            target,
            before,
            after,
            range,
            added: added.to_owned(),
            proof,
            undo_record,
        })
    }
    pub fn preview(&self) -> String {
        let removed = std::str::from_utf8(&self.before.bytes[self.range.clone()])
            .expect("checked UTF-8 range");
        format!("file: {}\nrange: {}..{} (UTF-8 file bytes)\nbefore_sha256: {}\nafter_sha256: {}\n- {:?}\n+ {:?}",self.target.relative.display(),self.range.start,self.range.end,hex(&digest(&self.before.bytes)),hex(&digest(&self.after)),removed,self.added)
    }
    pub fn confirmation(&self) -> &str {
        &self.proof
    }
    /// A caller must separately collect approval; wrong input consumes this review
    /// without touching either target or state. Source is one atomic rename, not a
    /// filesystem-wide or cross-file transaction.
    pub fn commit(self, state_path: &Path, answer: &str) -> Result<()> {
        if answer != self.proof {
            return Err(err("not approved; no change"));
        }
        let state = state_dir(state_path, &self.target.root)?;
        let _lock = lock(&state, &self.target.key)?;
        let verify = || -> Result<cap_std::fs::Permissions> {
            let (b, id, perm) = self.target.read()?;
            if id != self.before.id || b != self.before.bytes {
                return Err(err("changed after preview; no replacement performed"));
            }
            Ok(perm)
        };
        let perm = verify()?;
        if let Some(record_hash) = self.undo_record {
            if digest(&load_record(&state, self.target.key)?) != record_hash {
                return Err(err("checkpoint changed after review"));
            }
        }
        let (mut tmp, mut f) = fresh_temp(&self.target.parent)?;
        f.write_all(&self.after)?;
        f.set_permissions(perm)?;
        f.sync_all()?;
        let post_id = id(&f.metadata()?);
        drop(f);
        if self.undo_record.is_none() {
            let record = Checkpoint {
                key: self.target.key,
                before: digest(&self.before.bytes),
                after: digest(&self.after),
                post_id,
                start: self.range.start,
                new_len: self.added.len(),
                old: self.before.bytes[self.range.clone()].to_owned(),
            };
            store_record(&state, &record)?;
        }
        verify()?;
        self.target
            .parent
            .rename(&tmp.name, &self.target.parent, &self.target.name)?;
        tmp.live = false;
        sync_dir(&self.target.parent).map_err(|_| ReviewError::AfterPublish)?;
        if self.undo_record.is_some() {
            state
                .remove_file(checkpoint_name(&self.target.key))
                .map_err(|_| ReviewError::AfterPublish)?;
            sync_dir(&state).map_err(|_| ReviewError::AfterPublish)?;
        }
        Ok(())
    }
}
