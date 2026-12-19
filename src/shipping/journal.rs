//! 合同明细与地址写入共用的账本。永久保留锁文件，避免删除后锁住不同 inode。
use super::*;
use rand::RngCore;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Record {
    generation: [u8; 16],
    pub digest: [u8; 32],
}

pub(crate) struct Slot {
    pub(crate) origin: String,
    _lock: File,
    directory: File,
    path: PathBuf,
    key: [u8; 32],
}

fn unavailable() -> ApiError {
    conflict(
        "state_conflict",
        "收货地址写入无法可靠锁定或持久化，禁止提交",
    )
    .with_hint("检查共享状态目录、锁与待对账记录；禁止删除记录或自动重发")
}

fn busy() -> ApiError {
    conflict(
        "state_conflict",
        "同一合同已有收货地址写入正在执行或待对账，拒绝重复写入",
    )
    .with_hint("等待写入结束后仅 GET 对账；地址和整单均确认才解除，禁止自动重发")
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    ensure_dir(parent)?;
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => (),
        Err(e) => return Err(e),
    }
    File::open(parent)?.sync_all()
}

impl Slot {
    fn lock(cfg: &Config, ord: u64) -> ApiResult<Self> {
        let url = reqwest::Url::parse(&cfg.base_url).map_err(|_| unavailable())?;
        if cfg.state_dir.as_os_str().is_empty()
            || !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(unavailable());
        }
        // 同一账套的写入进程应使用相同 origin，切换登录身份时共用锁。
        let origin = url.origin().ascii_serialization();
        let key: [u8; 32] = Sha256::digest(format!("{origin}\n{ord}")).into();
        let dir = std::path::absolute(&cfg.state_dir)
            .map_err(|_| unavailable())?
            .join("shipping-writes-v1");
        ensure_dir(&dir).map_err(|_| unavailable())?;
        let stem = dir.join(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key));
        let lock_path = stem.with_extension("lock");
        if fs::symlink_metadata(&lock_path).is_ok_and(|m| !m.is_file()) {
            return Err(unavailable());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|_| unavailable())?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => busy(),
            TryLockError::Error(_) => unavailable(),
        })?;
        // 独立打开的文件描述符必须确实互斥，不能接受静默忽略锁的文件系统。
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .map_err(|_| unavailable())?;
        if !matches!(probe.try_lock(), Err(TryLockError::WouldBlock)) {
            return Err(unavailable());
        }
        Ok(Self {
            origin,
            _lock: lock,
            directory: File::open(dir).map_err(|_| unavailable())?,
            path: stem.with_extension("pending"),
            key,
        })
    }

    pub(crate) fn begin(cfg: &Config, ord: u64) -> ApiResult<Self> {
        let slot = Self::for_detail(cfg, ord)?;
        slot.check_detail_idle()?;
        Ok(slot)
    }

    /// 地址修改提交入口：取得与明细/旧地址写入相同的独占锁并检查完成账本，
    /// 但把已有 `.pending` 的判断交给调用方，使已落盘的 request_id 可以只读回报
    /// 历史状态而不是被 busy 挡住；新写入仍必须先确认没有待核记录。
    pub(crate) fn begin_address_modify(cfg: &Config, ord: u64) -> ApiResult<Self> {
        let slot = Self::lock(cfg, ord)?;
        slot.check_detail_idle()?;
        Ok(slot)
    }

    pub(super) fn pending_present(&self) -> ApiResult<bool> {
        Ok(self.read()?.is_some())
    }

    pub(crate) fn for_detail(cfg: &Config, ord: u64) -> ApiResult<Self> {
        let slot = Self::lock(cfg, ord)?;
        if slot.read()?.is_some() {
            return Err(busy());
        }
        Ok(slot)
    }

    pub(crate) fn detail_path(&self) -> PathBuf {
        self.path.with_extension("detail-v1")
    }

    pub(crate) fn sync_directory(&self) -> ApiResult<()> {
        self.directory
            .sync_all()
            .map_err(|_| ApiError::config("无法同步合同状态目录"))
    }

    // GET 即使遇到占用或损坏也可只读上游，但不能据此解除待对账状态。
    pub(super) fn pending(cfg: &Config, ord: u64) -> Option<Record> {
        Self::lock(cfg, ord).ok()?.read().ok()?
    }

    fn read(&self) -> ApiResult<Option<Record>> {
        match fs::symlink_metadata(&self.path) {
            Ok(m) if m.is_file() && m.len() == 81 => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            _ => return Err(unavailable()),
        }
        let file = File::open(&self.path).map_err(|_| unavailable())?;
        let mut bytes = Vec::new();
        file.take(82)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        if bytes.len() != 81 || bytes[48] != 2 || self.checksum(&bytes[..49]) != bytes[49..] {
            return Err(unavailable());
        }
        Ok(Some(Record {
            generation: bytes[..16].try_into().unwrap(),
            digest: bytes[16..48].try_into().unwrap(),
        }))
    }

    fn checksum(&self, bytes: &[u8]) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.key)
            .chain_update(bytes)
            .finalize()
            .into()
    }

    // create_new 保证不能覆盖旧记录。短写或崩溃留下的残缺记录同样阻止后续 PUT。
    pub(super) fn prepare(&self, digest: [u8; 32]) -> ApiResult<Record> {
        let mut generation = [0; 16];
        rand::rngs::OsRng
            .try_fill_bytes(&mut generation)
            .map_err(|_| unavailable())?;
        let mut file = File::create_new(&self.path).map_err(|_| unavailable())?;
        let mut bytes = generation.to_vec();
        bytes.extend_from_slice(&digest);
        bytes.push(2);
        bytes.extend_from_slice(&self.checksum(&bytes));
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| self.directory.sync_all())
            .map_err(|_| unavailable())?;
        Ok(Record { generation, digest })
    }

    // 必须在同一把锁下比较并删除。迟到 GET 即使目标摘要相同也不能核销新一代。
    pub(super) fn confirm(&self, record: &Record) -> ApiResult<()> {
        if self.read()?.as_ref() != Some(record) {
            return Err(busy());
        }
        fs::remove_file(&self.path).map_err(|_| unavailable())?;
        // 完整回读已通过。删除后的目录同步失败至多让旧记录在断电后重现，
        // 不能将已确认的保存误报为未确认。
        if self.directory.sync_all().is_err() {
            tracing::warn!("核销收货地址记录后同步目录失败，重启后可能需再次对账");
        }
        Ok(())
    }

    // 必须在同一把锁下比较并删除。迟到 GET 即使目标摘要相同也不能核销新一代。
    // 返回是否确实核销，供调用方记录日志。
    pub(super) fn reconcile(cfg: &Config, ord: u64, record: &Record) -> bool {
        Self::lock(cfg, ord)
            .and_then(|slot| slot.confirm(record))
            .is_ok()
    }
}
