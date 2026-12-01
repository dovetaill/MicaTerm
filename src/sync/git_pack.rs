use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Read,
};

use bytes::{Buf, Bytes, BytesMut};
use flate2::{Compression, Decompress, FlushDecompress, Status, read::ZlibEncoder};
use serde::{Deserialize, Serialize};
use sha1_smol::Sha1;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::{engine::storage_error, model::SyncError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GitOid(pub [u8; 20]);

impl GitOid {
    pub const ZERO: Self = Self([0; 20]);

    fn read(input: &mut &[u8]) -> Result<Self, SyncError> {
        let (oid, rest) = input
            .split_first_chunk()
            .ok_or_else(|| storage_error("Git 对象 ID 截断"))?;
        *input = rest;
        Ok(Self(*oid))
    }

    pub fn from_hex(value: impl AsRef<[u8]>) -> Result<Self, SyncError> {
        let mut oid = [0; 20];
        hex::decode_to_slice(value, &mut oid)
            .map_err(|e| storage_error(format!("无效的 Git 对象 ID：{e}")))?;
        Ok(Self(oid))
    }

    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    pub fn hash_object(kind: GitObjKind, body: &[u8]) -> Self {
        let name = match kind {
            GitObjKind::Commit => "commit",
            GitObjKind::Tree => "tree",
            GitObjKind::Blob => "blob",
            GitObjKind::Tag => "tag",
        };
        let mut hash = Sha1::from(format!("{name} {}\0", body.len()));
        hash.update(body);
        Self(hash.digest().bytes())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GitObjKind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
    Tag = 4,
}

pub const PKT_FLUSH: &[u8; 4] = b"0000";
const MAX_PKT_LEN: usize = 0xfff0;

#[derive(Debug, PartialEq, Eq)]
pub enum PktLine {
    Flush,
    Delim,
    ResponseEnd,
    Data(Bytes),
}

pub fn encode_pkt_line(payload: &[u8]) -> Result<Vec<u8>, SyncError> {
    check_limit(payload.len(), MAX_PKT_LEN - 4, "pkt-line 数据长度")?;
    let mut data = format!("{:04x}", payload.len() + 4).into_bytes();
    data.extend_from_slice(payload);
    Ok(data)
}

pub async fn read_pkt_line(input: &mut (impl AsyncRead + Unpin)) -> Result<PktLine, SyncError> {
    let read_error = |e: std::io::Error| SyncError::Network(format!("读取 Git pkt-line 失败：{e}"));
    let mut header = [0; 4];
    input.read_exact(&mut header).await.map_err(read_error)?;
    let len = pkt_length(&header)?;
    let mut payload = vec![0; len.saturating_sub(4)];
    input.read_exact(&mut payload).await.map_err(read_error)?;
    Ok(packet(len, payload.into()))
}

fn pkt_length(header: &[u8]) -> Result<usize, SyncError> {
    let mut size = [0; 2];
    hex::decode_to_slice(header, &mut size)
        .map_err(|e| storage_error(format!("无效的 pkt-line 长度：{e}")))?;
    match usize::from(u16::from_be_bytes(size)) {
        len @ (0..=2 | 4..=MAX_PKT_LEN) => Ok(len),
        len => Err(storage_error(format!("无效的 pkt-line 长度 {len}"))),
    }
}

fn packet(len: usize, payload: Bytes) -> PktLine {
    match len {
        0 => PktLine::Flush,
        1 => PktLine::Delim,
        2 => PktLine::ResponseEnd,
        _ => PktLine::Data(payload),
    }
}

/// SSH channel messages can split a pkt-line at any byte, including within its header.
pub(super) fn take_pkt_line(input: &mut BytesMut) -> Result<Option<PktLine>, SyncError> {
    let Some(header) = input.get(..4) else {
        return Ok(None);
    };
    let len = pkt_length(header)?;
    if input.len() < len {
        return Ok(None);
    }
    input.advance(4);
    Ok(Some(packet(
        len,
        input.split_to(len.saturating_sub(4)).freeze(),
    )))
}

pub fn demux_sideband(payload: &[u8]) -> Result<Option<&[u8]>, SyncError> {
    match payload.split_first() {
        Some((1, data)) => Ok(Some(data)),
        Some((2, progress)) => {
            tracing::debug!("Git: {}", String::from_utf8_lossy(progress));
            Ok(None)
        }
        Some((3, message)) => Err(storage_error(format!(
            "Git 远端错误：{}",
            String::from_utf8_lossy(message)
        ))),
        _ => Err(storage_error("无效的 Git sideband 通道")),
    }
}

pub const MAX_PACK_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PACK_OBJECTS: usize = 4_096;
pub const MAX_DELTA_DEPTH: usize = 64;
pub const MAX_OBJECT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TOTAL_UNPACKED_BYTES: usize = 128 * 1024 * 1024;

pub type GitObjects = BTreeMap<GitOid, (GitObjKind, Bytes)>;
pub type GitObject = (GitObjKind, Vec<u8>);

fn check_limit(value: usize, max: usize, what: &str) -> Result<(), SyncError> {
    if value > max {
        return Err(SyncError::ResourceLimitExceeded(format!(
            "{what} 超过 {max}"
        )));
    }
    Ok(())
}

fn charge_unpacked(total: &mut usize, size: usize) -> Result<(), SyncError> {
    *total += size;
    check_limit(*total, MAX_TOTAL_UNPACKED_BYTES, "Git 解包总字节数")
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], SyncError> {
    input
        .split_off(..len)
        .ok_or_else(|| storage_error("Git 对象数据截断"))
}

// Pack headers start with four size bits; delta source and result sizes start with seven.
fn read_size(input: &mut &[u8], mut byte: u8, first_bits: u32) -> Result<usize, SyncError> {
    let mut size = usize::from(byte & ((1 << first_bits) - 1));
    let mut shift = first_bits;
    while byte & 0x80 != 0 {
        byte = input.try_get_u8().map_err(storage_error)?;
        if shift > MAX_OBJECT_BYTES.ilog2() {
            return Err(SyncError::ResourceLimitExceeded(
                "Git 对象大小超出限制".into(),
            ));
        }
        size |= usize::from(byte & 0x7f) << shift;
        shift += 7;
    }
    check_limit(size, MAX_OBJECT_BYTES, "Git 对象字节数")?;
    Ok(size)
}

fn read_base_offset(input: &mut &[u8], offset: usize) -> Result<usize, SyncError> {
    let mut distance = 0u64;
    loop {
        let byte = input.try_get_u8().map_err(storage_error)?;
        distance = (distance << 7) + u64::from(byte & 0x7f);
        if distance > offset as u64 {
            return Err(storage_error("Git OFS_DELTA 基准偏移越界"));
        }
        if byte & 0x80 == 0 {
            return Ok(offset - distance as usize);
        }
        distance += 1;
    }
}

fn inflate(input: &mut &[u8], size: usize) -> Result<Bytes, SyncError> {
    let mut stream = Decompress::new(true);
    let mut body = Vec::with_capacity(size + 1);
    let status = stream
        .decompress_vec(input, &mut body, FlushDecompress::Finish)
        .map_err(|e| storage_error(format!("无效的 Git zlib 数据：{e}")))?;
    if status != Status::StreamEnd || body.len() != size {
        return Err(storage_error("Git zlib 流不完整或对象大小不符"));
    }
    *input = &input[stream.total_in() as usize..];
    Ok(body.into())
}

fn copy_field(input: &mut &[u8], flags: u8, bytes: u32) -> Result<usize, SyncError> {
    let mut value = 0;
    for i in 0..bytes {
        if flags & (1 << i) != 0 {
            value |= usize::from(input.try_get_u8().map_err(storage_error)?) << (8 * i);
        }
    }
    Ok(value)
}

fn apply_delta(base: &[u8], mut delta: &[u8], total: &mut usize) -> Result<Bytes, SyncError> {
    let first = delta.try_get_u8().map_err(storage_error)?;
    if read_size(&mut delta, first, 7)? != base.len() {
        return Err(storage_error("Git delta 基准对象大小不符"));
    }
    let first = delta.try_get_u8().map_err(storage_error)?;
    let size = read_size(&mut delta, first, 7)?;
    charge_unpacked(total, size)?;
    let mut body = Vec::with_capacity(size);
    while !delta.is_empty() {
        let op = delta.try_get_u8().map_err(storage_error)?;
        let data = match op {
            0 => return Err(storage_error("无效的 Git delta 指令 0")),
            1..=127 => take(&mut delta, usize::from(op))?,
            _ => {
                let offset = copy_field(&mut delta, op, 4)?;
                let len = copy_field(&mut delta, op >> 4, 3)?;
                let len = if len == 0 { 0x10000 } else { len };
                base.get(offset..)
                    .and_then(|tail| tail.get(..len))
                    .ok_or_else(|| storage_error("Git delta 复制范围越界"))?
            }
        };
        if data.len() > size - body.len() {
            return Err(storage_error("Git delta 超过声明的结果大小"));
        }
        body.extend_from_slice(data);
    }
    if body.len() != size {
        return Err(storage_error("Git delta 结果大小不符"));
    }
    Ok(body.into())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum DeltaBase {
    Offset(usize),
    Oid(GitOid),
}

pub fn unpack_v2(pack: &[u8]) -> Result<GitObjects, SyncError> {
    check_limit(pack.len(), MAX_PACK_BYTES, "Git Pack 字节数")?;
    let (content, trailer) = pack
        .split_last_chunk::<20>()
        .ok_or_else(|| storage_error("Git Pack 缺少校验和"))?;
    let mut input = content;
    if take(&mut input, 4)? != b"PACK" || input.try_get_u32().map_err(storage_error)? != 2 {
        return Err(storage_error("需要 PACK v2 文件头"));
    }
    let count = input.try_get_u32().map_err(storage_error)? as usize;
    check_limit(count, MAX_PACK_OBJECTS, "Git Pack 对象数")?;
    if &Sha1::from(content).digest().bytes() != trailer {
        return Err(storage_error("Git Pack SHA-1 校验失败"));
    }

    let mut total = 0;
    let mut ready = VecDeque::new();
    let mut waiting: BTreeMap<DeltaBase, Vec<(usize, Bytes)>> = BTreeMap::new();
    for _ in 0..count {
        let offset = content.len() - input.len();
        let header = input.try_get_u8().map_err(storage_error)?;
        let size = read_size(&mut input, header, 4)?;
        charge_unpacked(&mut total, size)?;
        let kind = match (header >> 4) & 7 {
            1 => GitObjKind::Commit,
            2 => GitObjKind::Tree,
            3 => GitObjKind::Blob,
            4 => GitObjKind::Tag,
            tag @ (6 | 7) => {
                let base = if tag == 6 {
                    DeltaBase::Offset(read_base_offset(&mut input, offset)?)
                } else {
                    DeltaBase::Oid(GitOid::read(&mut input)?)
                };
                waiting
                    .entry(base)
                    .or_default()
                    .push((offset, inflate(&mut input, size)?));
                continue;
            }
            tag => return Err(storage_error(format!("未知的 Git Pack 对象类型 {tag}"))),
        };
        ready.push_back((offset, kind, inflate(&mut input, size)?, 0));
    }
    if !input.is_empty() {
        return Err(storage_error("Git Pack 对象与校验和之间存在多余数据"));
    }

    // Each resolved object can unlock both offset and OID dependants, regardless of wire order.
    let mut objects = BTreeMap::new();
    while let Some((offset, kind, body, depth)) = ready.pop_front() {
        let oid = GitOid::hash_object(kind, &body);
        for base in [DeltaBase::Offset(offset), DeltaBase::Oid(oid)] {
            if let Some(deltas) = waiting.remove(&base) {
                check_limit(depth + 1, MAX_DELTA_DEPTH, "Git delta 链深度")?;
                for (child, delta) in deltas {
                    total -= delta.len();
                    ready.push_back((
                        child,
                        kind,
                        apply_delta(&body, &delta, &mut total)?,
                        depth + 1,
                    ));
                }
            }
        }
        objects.insert(oid, (kind, body));
    }
    if !waiting.is_empty() {
        return Err(storage_error("Git delta 基准对象缺失或存在循环引用"));
    }
    Ok(objects)
}

fn write_entry_header(pack: &mut Vec<u8>, tag: u8, mut size: usize) {
    let mut byte = (tag << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size != 0 {
        pack.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    pack.push(byte);
}

pub fn encode_pack_v2(objects: &[(GitObjKind, &[u8])]) -> Result<Vec<u8>, SyncError> {
    check_limit(objects.len(), MAX_PACK_OBJECTS, "Git Pack 对象数")?;
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend_from_slice(&(objects.len() as u32).to_be_bytes());
    let mut total = 0;
    for &(kind, body) in objects {
        check_limit(body.len(), MAX_OBJECT_BYTES, "Git 对象字节数")?;
        charge_unpacked(&mut total, body.len())?;
        write_entry_header(&mut pack, kind as u8, body.len());
        let remaining = MAX_PACK_BYTES.saturating_sub(pack.len() + 20);
        ZlibEncoder::new(body, Compression::default())
            .take(remaining as u64 + 1)
            .read_to_end(&mut pack)
            .map_err(storage_error)?;
        check_limit(pack.len() + 20, MAX_PACK_BYTES, "Git Pack 字节数")?;
    }
    pack.extend_from_slice(&Sha1::from(&pack).digest().bytes());
    Ok(pack)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitTreeEntry {
    pub mode: Vec<u8>,
    pub name: Vec<u8>,
    pub oid: GitOid,
}

pub(super) const TREE_MODE: &[u8] = b"40000";

pub fn git_tree_entry_cmp(a: &GitTreeEntry, b: &GitTreeEntry) -> Ordering {
    fn sort_name(entry: &GitTreeEntry) -> impl Iterator<Item = u8> + '_ {
        entry
            .name
            .iter()
            .copied()
            .chain((entry.mode == TREE_MODE).then_some(b'/'))
    }
    sort_name(a).cmp(sort_name(b))
}

fn check_tree_name(name: &[u8]) -> Result<(), SyncError> {
    if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0) {
        return Err(storage_error("无效的 Git 树条目名"));
    }
    Ok(())
}

pub(super) fn check_tree_path(path: &str) -> Result<(), SyncError> {
    path.as_bytes()
        .split(|&b| b == b'/')
        .try_for_each(check_tree_name)
}

fn check_entries(entries: &[GitTreeEntry]) -> Result<(), SyncError> {
    let mut names = BTreeSet::new();
    for entry in entries {
        check_tree_name(&entry.name)?;
        if !matches!(
            entry.mode.as_slice(),
            TREE_MODE | b"100644" | b"100755" | b"120000" | b"160000"
        ) {
            return Err(storage_error("无效的 Git 树条目模式"));
        }
        if entry.oid == GitOid::ZERO || !names.insert(&entry.name) {
            return Err(storage_error("Git 树条目包含空对象 ID 或重名条目"));
        }
    }
    Ok(())
}

fn take_until<'a>(input: &mut &'a [u8], delimiter: u8) -> Result<&'a [u8], SyncError> {
    let end = input
        .iter()
        .position(|&b| b == delimiter)
        .ok_or_else(|| storage_error("Git 对象缺少分隔符"))?;
    let (field, rest) = input.split_at(end);
    *input = &rest[1..];
    Ok(field)
}

pub fn parse_tree(mut body: &[u8]) -> Result<Vec<GitTreeEntry>, SyncError> {
    let mut entries = Vec::new();
    while !body.is_empty() {
        let mode = take_until(&mut body, b' ')?;
        let name = take_until(&mut body, 0)?;
        let oid = GitOid::read(&mut body)?;
        entries.push(GitTreeEntry {
            mode: mode.into(),
            name: name.into(),
            oid,
        });
    }
    check_entries(&entries)?;
    if !entries.is_sorted_by(|a, b| git_tree_entry_cmp(a, b).is_lt()) {
        return Err(storage_error("Git 树条目排序无效"));
    }
    Ok(entries)
}

fn write_sorted_tree(mut entries: Vec<&GitTreeEntry>) -> Vec<u8> {
    entries.sort_unstable_by(|a, b| git_tree_entry_cmp(a, b));
    let mut body = Vec::new();
    for entry in entries {
        body.extend_from_slice(&entry.mode);
        body.push(b' ');
        body.extend_from_slice(&entry.name);
        body.push(0);
        body.extend_from_slice(&entry.oid.0);
    }
    body
}

pub fn encode_tree(entries: &[GitTreeEntry]) -> Result<Vec<u8>, SyncError> {
    check_entries(entries)?;
    Ok(write_sorted_tree(entries.iter().collect()))
}

pub fn parse_commit_tree(mut body: &[u8]) -> Result<GitOid, SyncError> {
    let tree = take_until(&mut body, b'\n')?
        .strip_prefix(b"tree ")
        .ok_or_else(|| storage_error("Git 提交缺少根树 ID"))?;
    GitOid::from_hex(tree)
}

pub fn encode_commit(
    tree: GitOid,
    parent: Option<GitOid>,
    timestamp: i64,
    message: &str,
) -> Vec<u8> {
    let mut body = format!("tree {}\n", tree.to_hex());
    if let Some(parent) = parent {
        body.push_str(&format!("parent {}\n", parent.to_hex()));
    }
    let identity = format!("Mica Term <sync@mica-term.local> {timestamp} +0000");
    body.push_str(&format!(
        "author {identity}\ncommitter {identity}\n\n{message}"
    ));
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body.into_bytes()
}

fn parent_and_name(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub fn apply_tree_mutations(
    existing_objects: &GitObjects,
    base_root_tree: Option<GitOid>,
    upserts: &BTreeMap<String, Bytes>,
    deletes: &[String],
) -> Result<(GitOid, Vec<GitObject>), SyncError> {
    // Load only ancestors of edited paths. An unrelated subtree (or gitlink) can stay opaque.
    let mut paths = BTreeSet::from([""]);
    for path in upserts.keys().chain(deletes) {
        check_tree_path(path)?;
        paths.extend(path.match_indices('/').map(|(i, _)| &path[..i]));
    }
    let directories: BTreeMap<_, _> = paths.into_iter().zip(0usize..).collect();
    let mut trees: Vec<BTreeMap<Vec<u8>, GitTreeEntry>> = Vec::with_capacity(directories.len());
    let mut empty_before = Vec::with_capacity(directories.len());
    for &dir in directories.keys() {
        let base = if dir.is_empty() {
            base_root_tree
        } else {
            let (parent, name) = parent_and_name(dir);
            match trees[directories[parent]].get(name.as_bytes()) {
                Some(entry) if entry.mode == TREE_MODE => Some(entry.oid),
                Some(_) => return Err(storage_error(format!("Git 路径 {dir} 被非目录条目占用"))),
                None => None,
            }
        };
        let entries = match base {
            Some(oid) => match existing_objects.get(&oid) {
                Some((GitObjKind::Tree, body)) => parse_tree(body)?
                    .into_iter()
                    .map(|entry| (entry.name.clone(), entry))
                    .collect(),
                _ => {
                    return Err(storage_error(format!(
                        "Git 树对象 {} 缺失或类型不符",
                        oid.to_hex()
                    )));
                }
            },
            None => BTreeMap::new(),
        };
        empty_before.push(entries.is_empty());
        trees.push(entries);
    }

    let mut added = BTreeMap::new();
    let mut stage = |kind, body: &[u8]| {
        let oid = GitOid::hash_object(kind, body);
        if !existing_objects.contains_key(&oid) {
            added.entry(oid).or_insert_with(|| (kind, body.to_vec()));
        }
        oid
    };
    let edits = deletes
        .iter()
        .map(|path| (path, None))
        .chain(upserts.iter().map(|(path, body)| (path, Some(body))));
    for (path, body) in edits {
        let (parent, name) = parent_and_name(path);
        let entries = &mut trees[directories[parent]];
        let old = entries.get(name.as_bytes());
        if directories.contains_key(path.as_str()) || old.is_some_and(|e| e.mode == TREE_MODE) {
            return Err(storage_error(format!("Git 文件路径 {path} 被目录占用")));
        }
        match body {
            Some(body) => {
                let mode = if old.is_some_and(|e| e.mode == b"100755") {
                    b"100755"
                } else {
                    b"100644"
                };
                let entry = GitTreeEntry {
                    mode: mode.to_vec(),
                    name: name.into(),
                    oid: stage(GitObjKind::Blob, body),
                };
                entries.insert(entry.name.clone(), entry);
            }
            None => {
                entries.remove(name.as_bytes());
            }
        }
    }

    // Children sort after their parents. Rebuild each touched directory exactly once, bottom up.
    for (&dir, &index) in directories.iter().rev() {
        if dir.is_empty() {
            break;
        }
        let (parent, name) = parent_and_name(dir);
        let parent = directories[parent];
        if trees[index].is_empty() {
            if !empty_before[index] {
                trees[parent].remove(name.as_bytes());
            }
        } else {
            let oid = stage(
                GitObjKind::Tree,
                &write_sorted_tree(trees[index].values().collect()),
            );
            let entry = GitTreeEntry {
                mode: TREE_MODE.into(),
                name: name.into(),
                oid,
            };
            trees[parent].insert(entry.name.clone(), entry);
        }
    }
    let root = stage(
        GitObjKind::Tree,
        &write_sorted_tree(trees[0].values().collect()),
    );
    Ok((root, added.into_values().collect()))
}

#[cfg(test)]
#[path = "../../tests/support/bare_repo.rs"]
pub(super) mod test_git;

#[cfg(test)]
mod tests {
    use super::*;
    use test_git::BareRepo;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn pkt_lines_stream_across_reads_and_demultiplex_all_channels() {
        let binary = [1, 0, 0xff, b'\n'];
        let mut frames = b"0000000100020004".to_vec();
        frames.extend(encode_pkt_line(&binary).unwrap());
        let (mut tx, mut rx) = tokio::io::duplex(2);
        let writer = tokio::spawn(async move { tx.write_all(&frames).await.unwrap() });
        for expected in [
            PktLine::Flush,
            PktLine::Delim,
            PktLine::ResponseEnd,
            PktLine::Data(Bytes::new()),
            PktLine::Data(binary.to_vec().into()),
        ] {
            assert_eq!(read_pkt_line(&mut rx).await.unwrap(), expected);
        }
        writer.await.unwrap();
        assert_eq!(demux_sideband(&binary).unwrap(), Some(&binary[1..]));
        assert_eq!(demux_sideband(b"\x02progress").unwrap(), None);
        assert!(
            matches!(demux_sideband(b"\x03denied"), Err(SyncError::Storage(msg)) if msg.contains("denied"))
        );
        for invalid in [&b""[..], b"\x00", b"\x04bad"] {
            assert!(demux_sideband(invalid).is_err());
        }
        let max = vec![0xff; MAX_PKT_LEN - 4];
        let encoded = encode_pkt_line(&max).unwrap();
        assert_eq!(&encoded[..4], b"fff0");
        assert_eq!(
            read_pkt_line(&mut &encoded[..]).await.unwrap(),
            PktLine::Data(max.into())
        );
        assert!(encode_pkt_line(&vec![0; MAX_PKT_LEN - 3]).is_err());
        for mut invalid in [
            &b"0003"[..],
            b"+004",
            b"00g4",
            b"fff1",
            b"ffff",
            b"00",
            b"0006x",
        ] {
            assert!(read_pkt_line(&mut invalid).await.is_err(), "{invalid:?}");
        }
    }

    fn pack_header(count: u32) -> Vec<u8> {
        let mut pack = b"PACK\0\0\0\x02".to_vec();
        pack.extend_from_slice(&count.to_be_bytes());
        pack
    }

    fn finish(mut pack: Vec<u8>) -> Vec<u8> {
        pack.extend_from_slice(&Sha1::from(&pack).digest().bytes());
        pack
    }

    fn entry(pack: &mut Vec<u8>, tag: u8, base: &[u8], body: &[u8]) {
        write_entry_header(pack, tag, body.len());
        pack.extend_from_slice(base);
        ZlibEncoder::new(body, Compression::fast())
            .read_to_end(pack)
            .unwrap();
    }

    #[test]
    fn oid_and_full_objects_match_git_and_round_trip() {
        assert_eq!(
            GitOid::hash_object(GitObjKind::Blob, b"").to_hex(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            GitOid::hash_object(GitObjKind::Tree, b"").to_hex(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(GitOid::from_hex("0".repeat(40)).unwrap(), GitOid::ZERO);
        for invalid in ["abc".into(), "g".repeat(40), "0".repeat(42)] {
            assert!(GitOid::from_hex(invalid).is_err());
        }
        let larger = vec![17; 4097];
        let objects = [
            (GitObjKind::Commit, &b"commit"[..]),
            (GitObjKind::Tree, b""),
            (GitObjKind::Blob, &larger),
            (GitObjKind::Tag, b"tag"),
        ];
        let map = unpack_v2(&encode_pack_v2(&objects).unwrap()).unwrap();
        assert_eq!(map.len(), objects.len());
        for (kind, body) in objects {
            assert_eq!(
                map[&GitOid::hash_object(kind, body)],
                (kind, Bytes::copy_from_slice(body))
            );
        }
        assert!(unpack_v2(&encode_pack_v2(&[]).unwrap()).unwrap().is_empty());
    }

    #[test]
    fn resolves_forward_ref_and_offset_chains_and_rejects_unresolved_bases() {
        let blob = |s: &[u8]| GitOid::hash_object(GitObjKind::Blob, s);
        let mut pack = pack_header(4);
        let first = pack.len();
        entry(&mut pack, 7, &blob(b"abc").0, b"\x03\x04\x90\x03\x01d");
        let distance = (pack.len() - first) as u8;
        entry(&mut pack, 6, &[distance], b"\x04\x05\x90\x04\x01e");
        entry(&mut pack, 7, &blob(b"ab").0, b"\x02\x03\x90\x02\x01c");
        entry(&mut pack, 3, &[], b"ab");
        let objects = unpack_v2(&finish(pack)).unwrap();
        for expected in [&b"ab"[..], b"abc", b"abcd", b"abcde"] {
            assert_eq!(objects[&blob(expected)].1.as_ref(), expected);
        }
        let mut cycle = pack_header(2);
        entry(&mut cycle, 7, &blob(b"a").0, b"\x01\x01\x01b");
        entry(&mut cycle, 7, &blob(b"b").0, b"\x01\x01\x01a");
        assert!(matches!(
            unpack_v2(&finish(cycle)),
            Err(SyncError::Storage(_))
        ));
        for (tag, base) in [
            (7, &blob(b"missing").0[..]),
            (6, &[1][..]),
            (6, &[0xff, 1][..]),
        ] {
            let mut pack = pack_header(1);
            entry(&mut pack, tag, base, b"\x01\x01\x01x");
            assert!(matches!(
                unpack_v2(&finish(pack)),
                Err(SyncError::Storage(_))
            ));
        }
    }

    #[test]
    fn enforces_delta_instructions_and_both_sides_of_the_depth_limit() {
        for depth in [MAX_DELTA_DEPTH, MAX_DELTA_DEPTH + 1] {
            let mut pack = pack_header(depth as u32 + 1);
            let mut previous = pack.len();
            entry(&mut pack, 3, &[], b"a");
            for _ in 0..depth {
                let offset = pack.len();
                entry(
                    &mut pack,
                    6,
                    &[(offset - previous) as u8],
                    b"\x01\x01\x90\x01",
                );
                previous = offset;
            }
            let result = unpack_v2(&finish(pack));
            if depth == MAX_DELTA_DEPTH {
                assert_eq!(result.unwrap().len(), 1);
            } else {
                assert!(matches!(result, Err(SyncError::ResourceLimitExceeded(_))));
            }
        }
        for delta in [
            &b"\x02\x01\x01x"[..],
            b"\x01\x01\x00",
            b"\x01\x01\x91\xff\x01",
            b"\x01\x01\x02ab",
            b"\x01\x02\x01x",
            b"\x01\x01\x01",
            b"\x01\x01\x80",
        ] {
            assert!(matches!(
                apply_delta(b"x", delta, &mut 0),
                Err(SyncError::Storage(_))
            ));
        }
        let base = vec![0xaa; 0x10000];
        assert_eq!(
            apply_delta(&base, b"\x80\x80\x04\x80\x80\x04\x80", &mut 0).unwrap(),
            base
        );
        let mut total = MAX_TOTAL_UNPACKED_BYTES;
        assert!(matches!(
            apply_delta(b"x", b"\x01\x01\x01a", &mut total),
            Err(SyncError::ResourceLimitExceeded(_))
        ));
    }

    #[test]
    fn rejects_corrupt_pack_framing_zlib_sizes_and_resource_overruns() {
        let pack = encode_pack_v2(&[(GitObjKind::Blob, b"abc")]).unwrap();
        let content = &pack[..pack.len() - 20];
        let mut checksum = pack.clone();
        *checksum.last_mut().unwrap() ^= 1;
        assert!(unpack_v2(&checksum).is_err());
        for (index, value) in [
            (0, b'X'),
            (7, 3),
            (11, 0),
            (11, 2),
            (12, 0x53),
            (12, 0x32),
            (12, 0x34),
            (13, 0xff),
        ] {
            let mut bad = content.to_vec();
            bad[index] = value;
            assert!(matches!(
                unpack_v2(&finish(bad)),
                Err(SyncError::Storage(_))
            ));
        }
        assert!(unpack_v2(&finish(content[..content.len() - 1].to_vec())).is_err());
        let mut extra = content.to_vec();
        extra.push(0);
        assert!(unpack_v2(&finish(extra)).is_err());
        let mut big_object = pack_header(1);
        write_entry_header(&mut big_object, 3, MAX_OBJECT_BYTES + 1);
        for bytes in [
            finish(big_object),
            finish(pack_header(MAX_PACK_OBJECTS as u32 + 1)),
            vec![0; MAX_PACK_BYTES + 1],
        ] {
            assert!(matches!(
                unpack_v2(&bytes),
                Err(SyncError::ResourceLimitExceeded(_))
            ));
        }
        assert!(matches!(
            encode_pack_v2(&vec![(GitObjKind::Blob, &[][..]); MAX_PACK_OBJECTS + 1]),
            Err(SyncError::ResourceLimitExceeded(_))
        ));
    }

    #[test]
    fn tree_and_commit_codecs_reject_damaged_entries_and_keep_raw_bytes() {
        let oid = GitOid([1; 20]);
        let file = |mode: &[u8], name: &[u8]| GitTreeEntry {
            mode: mode.into(),
            name: name.into(),
            oid,
        };
        let dir = file(TREE_MODE, b"foo");
        let sibling = file(b"100644", b"foo-bar");
        let raw = file(b"100755", b"\xff\n file");
        let tree = encode_tree(&[dir.clone(), raw.clone(), sibling.clone()]).unwrap();
        assert_eq!(
            parse_tree(&tree).unwrap(),
            [sibling.clone(), dir.clone(), raw]
        );
        assert!(encode_tree(&[dir.clone(), file(b"100644", b"foo")]).is_err());
        assert!(encode_tree(&[file(b"040000", b"x")]).is_err());
        for name in [&b"."[..], b"..", b"a/b", b"", b"a\0b"] {
            assert!(encode_tree(&[file(b"100644", name)]).is_err());
        }
        let mut unsorted = encode_tree(&[dir]).unwrap();
        unsorted.extend(encode_tree(&[sibling]).unwrap());
        assert!(parse_tree(&unsorted).is_err());
        assert!(parse_tree(&tree[..tree.len() - 1]).is_err());
        assert_eq!(
            parse_commit_tree(&encode_commit(oid, None, 1, "msg")).unwrap(),
            oid
        );
        let mut binary_message = format!("tree {}\n\n", oid.to_hex()).into_bytes();
        binary_message.push(0xff);
        assert_eq!(parse_commit_tree(&binary_message).unwrap(), oid);
        for body in [&b"tree xyz\n"[..], b"parent bad\n", b"no newline"] {
            assert!(parse_commit_tree(body).is_err());
        }
    }

    #[test]
    fn mutations_reject_obstructions_and_damaged_required_trees() {
        let oid = GitOid([1; 20]);
        let upserts = BTreeMap::from([("sync/file".into(), Bytes::from_static(b"x"))]);
        for mode in [b"100644", b"100755", b"120000", b"160000"] {
            let body = encode_tree(&[GitTreeEntry {
                mode: mode.to_vec(),
                name: b"sync".to_vec(),
                oid,
            }])
            .unwrap();
            let root = GitOid::hash_object(GitObjKind::Tree, &body);
            let objects = BTreeMap::from([(root, (GitObjKind::Tree, body.into()))]);
            assert!(matches!(
                apply_tree_mutations(&objects, Some(root), &upserts, &[]),
                Err(SyncError::Storage(_))
            ));
            assert!(matches!(
                apply_tree_mutations(
                    &objects,
                    Some(root),
                    &BTreeMap::new(),
                    &["sync/file".into()]
                ),
                Err(SyncError::Storage(_))
            ));
        }
        for objects in [
            GitObjects::new(),
            BTreeMap::from([(oid, (GitObjKind::Blob, Bytes::new()))]),
            BTreeMap::from([(oid, (GitObjKind::Tree, Bytes::from_static(b"broken")))]),
        ] {
            assert!(matches!(
                apply_tree_mutations(&objects, Some(oid), &upserts, &[]),
                Err(SyncError::Storage(_))
            ));
        }
        let (root, added) = apply_tree_mutations(&GitObjects::new(), None, &upserts, &[]).unwrap();
        let objects = added
            .into_iter()
            .map(|(kind, body)| (GitOid::hash_object(kind, &body), (kind, body.into())))
            .collect();
        let (same, unchanged) =
            apply_tree_mutations(&objects, Some(root), &upserts, &["missing/path".into()]).unwrap();
        assert_eq!(same, root);
        assert!(unchanged.is_empty());
        let (empty, added) = apply_tree_mutations(
            &objects,
            Some(root),
            &BTreeMap::new(),
            &["sync/file".into()],
        )
        .unwrap();
        assert_eq!(empty, GitOid::hash_object(GitObjKind::Tree, b""));
        assert_eq!(added, [(GitObjKind::Tree, vec![])]);
    }

    #[test]
    fn unpacks_real_git_offset_and_reference_deltas() {
        let repo = BareRepo::new();
        let text: String = (0..512)
            .map(|i| format!("a distinct line {i:04} of the snapshot\n"))
            .collect();
        let mut expected = GitObjects::new();
        let mut list = String::new();
        for i in 0..8 {
            let mut body = text.as_bytes().to_vec();
            body[1000 + 2 * i] = b'!';
            let hex = repo.line(&["hash-object", "-w", "--stdin"], &body);
            expected.insert(
                GitOid::from_hex(&hex).unwrap(),
                (GitObjKind::Blob, body.into()),
            );
            list.push_str(&format!("{hex}\n"));
        }
        for (option, tag) in [("--no-delta-base-offset", 7), ("--delta-base-offset", 6)] {
            let pack = repo.git(
                &[
                    "pack-objects",
                    "--stdout",
                    "--no-reuse-object",
                    "--window=16",
                    "--threads=1",
                    option,
                ],
                list.as_bytes(),
            );
            let indexed = repo.line(&["index-pack", "--stdin", "--strict"], &pack);
            let idx = format!(
                "objects/pack/pack-{}.idx",
                indexed.strip_prefix("pack\t").unwrap()
            );
            let listing = repo.line(&["verify-pack", "-v", &idx], b"");
            let mut deltas = 0;
            for line in listing.lines() {
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields.len() == 7 && fields[1] == "blob" {
                    let offset: usize = fields[4].parse().unwrap();
                    assert_eq!((pack[offset] >> 4) & 7, tag);
                    deltas += 1;
                }
            }
            assert!(deltas > 0, "{listing}");
            assert_eq!(unpack_v2(&pack).unwrap(), expected);
        }
    }

    #[test]
    fn git_accepts_incremental_tree_mutations_and_preserves_unrelated_entries() {
        let repo = BareRepo::new();
        let readme = repo.line(&["hash-object", "-w", "--stdin"], b"# Read me\n");
        let script = repo.line(&["hash-object", "-w", "--stdin"], b"#!/bin/sh\nexit 0\n");
        let link = repo.line(&["hash-object", "-w", "--stdin"], b"README.md");
        let empty = repo.line(&["mktree"], b"");
        let seed = repo.line(&["commit-tree", &empty], b"seed\n");
        let foo_tree = repo.line(
            &["mktree"],
            format!("100644 blob {readme}\tinside\n").as_bytes(),
        );
        let old_tree = repo.line(
            &["mktree"],
            format!("100644 blob {script}\told\n").as_bytes(),
        );
        let fixture = format!(
            "100644 blob {readme}\tREADME.md\0\
            100755 blob {script}\trun\0\
            120000 blob {link}\tlink\0\
            160000 commit {seed}\tmodule\0\
            040000 tree {foo_tree}\tfoo\0\
            100644 blob {readme}\tfoo-bar\0\
            040000 tree {old_tree}\tobsolete\0\
            100644 blob {readme}\t"
        );
        let mut fixture = fixture.into_bytes();
        fixture.extend_from_slice(b"raw-\xff\0");
        let base_tree = repo.line(&["mktree", "-z"], &fixture);
        let parent = repo.line(&["commit-tree", &base_tree, "-p", &seed], b"fixture\n");
        let pack = repo.git(&["pack-objects", "--stdout", "--revs"], parent.as_bytes());
        let mut objects = unpack_v2(&pack).unwrap();
        let parent = GitOid::from_hex(parent).unwrap();
        let base = parse_commit_tree(&objects[&parent].1).unwrap();
        // Shallow/sparse callers need no objects behind untouched tree entries.
        objects.remove(&GitOid::from_hex(&foo_tree).unwrap());
        let upserts = BTreeMap::from([
            ("Sync/manifest.json".into(), Bytes::from_static(b"{}")),
            (
                "Sync/snapshots/new.mica.enc".into(),
                Bytes::from_static(b"ciphertext"),
            ),
        ]);
        let (root, mut added) =
            apply_tree_mutations(&objects, Some(base), &upserts, &["obsolete/old".into()]).unwrap();
        assert_eq!(added.len(), 5); // two blobs, snapshots/, Sync/, and the root
        let commit = encode_commit(root, Some(parent), 1_700_000_000, "sync\n");
        let tip = GitOid::hash_object(GitObjKind::Commit, &commit).to_hex();
        added.push((GitObjKind::Commit, commit));
        let refs: Vec<_> = added
            .iter()
            .map(|(kind, body)| (*kind, body.as_slice()))
            .collect();
        repo.git(
            &["index-pack", "--stdin", "--strict"],
            &encode_pack_v2(&refs).unwrap(),
        );
        repo.git(&["update-ref", "refs/heads/main", &tip], b"");
        assert!(repo.git(&["fsck", "--full"], b"").is_empty());
        assert_eq!(
            repo.git(&["cat-file", "blob", "HEAD:Sync/manifest.json"], b""),
            b"{}"
        );
        assert_eq!(
            repo.git(
                &["cat-file", "blob", "HEAD:Sync/snapshots/new.mica.enc"],
                b""
            ),
            b"ciphertext"
        );
        let before = repo.git(&["ls-tree", "-z", &base_tree], b"");
        let after = repo.git(&["ls-tree", "-z", "HEAD"], b"");
        let unchanged: Vec<_> = before
            .split(|&b| b == 0)
            .filter(|line| !line.ends_with(b"\tobsolete"))
            .collect();
        let actual: Vec<_> = after
            .split(|&b| b == 0)
            .filter(|line| !line.ends_with(b"\tSync"))
            .collect();
        assert_eq!(actual, unchanged); // Git's modes, OIDs, spelling and sort order, including foo-bar before foo/
        assert_eq!(repo.line(&["rev-parse", "HEAD^"], b""), parent.to_hex());
    }
}
