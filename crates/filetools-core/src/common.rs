//! Shared helpers: BLAKE3 + SHA-256 hashing, sample hash, on-disk hash
//! cache, bounded parallel map, trash, atomic copy, history/error log.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

pub fn mtime_secs(md: &fs::Metadata) -> i64 {
    mtime_parts(md).0
}

/// (mtime 초, 나노초). 1970년 이전도 부호를 유지한다.
pub fn mtime_parts(md: &fs::Metadata) -> (i64, i64) {
    match md.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as i64),
            Err(e) => {
                let d = e.duration();
                if d.subsec_nanos() == 0 {
                    (-(d.as_secs() as i64), 0)
                } else {
                    (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos() as i64)
                }
            }
        },
        Err(_) => (0, 0),
    }
}

/// (ctime 초, 나노초). 내용을 다시 쓰면 mtime을 복원해도 ctime은 바뀌므로
/// 해시 캐시 키에 넣으면 stale 해시를 막을 수 있다.
#[cfg(unix)]
pub fn ctime_parts(md: &fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (md.ctime(), md.ctime_nsec())
}
#[cfg(not(unix))]
pub fn ctime_parts(_md: &fs::Metadata) -> (i64, i64) {
    (0, 0)
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 무작위 접미사 (16바이트 hex). 임시 파일명을 예측할 수 없게 한다.
pub fn random_suffix() -> String {
    let mut buf = [0u8; 16];
    let filled = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !filled {
        // urandom이 없으면 시간+pid+카운터로 섞는다 (그래도 create_new가
        // 기존 파일/심링크를 따라가지 않으므로 안전성은 유지된다).
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut x = nanos ^ ((std::process::id() as u128) << 64)
            ^ (SEQ.fetch_add(1, Ordering::Relaxed) as u128);
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x >> 64) as u8;
        }
    }
    hex(&buf)
}

/// 일반 파일만 연다. FIFO/소켓/장치 파일은 열기에서 영원히 멈출 수 있어
/// O_NONBLOCK으로 열고 fstat으로 일반 파일인지 확인한 뒤 차단 모드로
/// 되돌린다. 심볼릭 링크 대상이 특수 파일이어도 마찬가지다.
pub fn open_regular_file(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let f = opts.open(path)?;
    let md = f.metadata()?;
    if !md.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("일반 파일이 아닙니다 (특수 파일은 건너뜁니다): {}", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let flags = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(f.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
        }
    }
    Ok(f)
}

/// 일반 파일 전체를 읽는다 (특수 파일이면 오류).
pub fn read_regular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = open_regular_file(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

/// 예측 불가능한 이름으로 임시 파일을 새로 만든다. O_CREAT|O_EXCL이라
/// 미리 심어 둔 심링크/파일을 절대 따라가거나 덮어쓰지 않는다.
pub fn create_temp_file(dir: &Path, prefix: &str) -> std::io::Result<(PathBuf, fs::File)> {
    for _ in 0..100 {
        let candidate = dir.join(format!("{prefix}-{}-{}", std::process::id(), random_suffix()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "임시 파일 이름을 만들 수 없습니다",
    ))
}

/// 폴더 내용을 디스크에 확정한다 (rename 내구성). 실패는 무시 가능.
pub fn sync_dir(dir: &Path) {
    if let Ok(f) = fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

/// 원자적 파일 쓰기: 같은 폴더에 안전한 임시 파일로 쓰고 fsync한 뒤
/// rename으로 교체한다. 도중에 죽어도 옛 파일이 깨지지 않는다.
pub fn write_file_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let (tmp, mut f) = create_temp_file(parent, ".omafiletools-write")
        .map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        f.write_all(content).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        sync_dir(parent);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn data_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_DATA_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("omafiletools");
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share/omafiletools")
}

pub fn cache_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("omafiletools");
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/omafiletools")
}

/// Worker count: cores x2, capped at 16, at least 1.
pub fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() * 2).min(16))
        .unwrap_or(4)
        .max(1)
}

/// Bounded parallel map. Results keep input order. Stops starting new work
/// when `cancel` is set; unfinished slots stay `None`.
pub fn parallel_map<T, R, F>(items: &[T], workers: usize, cancel: &AtomicBool, f: F) -> Vec<Option<R>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let n = items.len();
    let out: Mutex<Vec<Option<R>>> = Mutex::new((0..n).map(|_| None).collect());
    if n == 0 {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    let workers = workers.max(1).min(n);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    return;
                }
                let r = f(&items[i]);
                out.lock().unwrap()[i] = Some(r);
            });
        }
    });
    out.into_inner().unwrap()
}

// ---------------------------------------------------------------- BLAKE3
// Pure-Rust sequential BLAKE3 (unkeyed, 32-byte output). Verified against
// the official test vectors in tests/core.rs.

const IV: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;
const CHUNK_LEN: usize = 1024;
const BLOCK_LEN: usize = 64;

fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

fn round_fn(state: &mut [u32; 16], m: &[u32; 16]) {
    g(state, 0, 4, 8, 12, m[0], m[1]);
    g(state, 1, 5, 9, 13, m[2], m[3]);
    g(state, 2, 6, 10, 14, m[4], m[5]);
    g(state, 3, 7, 11, 15, m[6], m[7]);
    g(state, 0, 5, 10, 15, m[8], m[9]);
    g(state, 1, 6, 11, 12, m[10], m[11]);
    g(state, 2, 7, 8, 13, m[12], m[13]);
    g(state, 3, 4, 9, 14, m[14], m[15]);
}

fn permute(m: &mut [u32; 16]) {
    let old = *m;
    for i in 0..16 {
        m[i] = old[MSG_PERMUTATION[i]];
    }
}

fn compress(
    cv: &[u32; 8],
    block: &[u8; BLOCK_LEN],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut msg = [0u32; 16];
    for i in 0..16 {
        msg[i] = u32::from_le_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    let mut state = [
        cv[0], cv[1], cv[2], cv[3], cv[4], cv[5], cv[6], cv[7], IV[0], IV[1], IV[2], IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    round_fn(&mut state, &msg);
    for _ in 0..6 {
        permute(&mut msg);
        round_fn(&mut state, &msg);
    }
    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= cv[i];
    }
    state
}

#[derive(Clone)]
struct Output {
    input_cv: [u32; 8],
    block: [u8; BLOCK_LEN],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Output {
    fn chaining_value(&self) -> [u32; 8] {
        let words = compress(
            &self.input_cv,
            &self.block,
            self.counter,
            self.block_len,
            self.flags,
        );
        let mut cv = [0u32; 8];
        cv.copy_from_slice(&words[..8]);
        cv
    }
    fn root_bytes(&self) -> [u8; 32] {
        let words = compress(
            &self.input_cv,
            &self.block,
            self.counter,
            self.block_len,
            self.flags | ROOT,
        );
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[i * 4..i * 4 + 4].copy_from_slice(&words[i].to_le_bytes());
        }
        out
    }
}

struct ChunkState {
    cv: [u32; 8],
    chunk_counter: u64,
    buf: [u8; BLOCK_LEN],
    buf_len: usize,
    blocks_compressed: u8,
    flags: u32,
}

impl ChunkState {
    fn new(chunk_counter: u64) -> Self {
        ChunkState {
            cv: IV,
            chunk_counter,
            buf: [0; BLOCK_LEN],
            buf_len: 0,
            blocks_compressed: 0,
            flags: 0,
        }
    }
    fn len(&self) -> usize {
        BLOCK_LEN * self.blocks_compressed as usize + self.buf_len
    }
    fn start_flag(&self) -> u32 {
        if self.blocks_compressed == 0 {
            CHUNK_START
        } else {
            0
        }
    }
    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.buf_len == BLOCK_LEN {
                let words = compress(
                    &self.cv,
                    &self.buf,
                    self.chunk_counter,
                    BLOCK_LEN as u32,
                    self.flags | self.start_flag(),
                );
                self.cv.copy_from_slice(&words[..8]);
                self.blocks_compressed += 1;
                self.buf = [0; BLOCK_LEN];
                self.buf_len = 0;
            }
            let want = BLOCK_LEN - self.buf_len;
            let take = want.min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
        }
    }
    fn output(&self) -> Output {
        Output {
            input_cv: self.cv,
            block: self.buf,
            counter: self.chunk_counter,
            block_len: self.buf_len as u32,
            flags: self.flags | self.start_flag() | CHUNK_END,
        }
    }
}

fn parent_output(left_cv: [u32; 8], right_cv: [u32; 8]) -> Output {
    let mut block = [0u8; BLOCK_LEN];
    for i in 0..8 {
        block[i * 4..i * 4 + 4].copy_from_slice(&left_cv[i].to_le_bytes());
        block[32 + i * 4..32 + i * 4 + 4].copy_from_slice(&right_cv[i].to_le_bytes());
    }
    Output {
        input_cv: IV,
        block,
        counter: 0,
        block_len: BLOCK_LEN as u32,
        flags: PARENT,
    }
}

fn parent_cv(left_cv: [u32; 8], right_cv: [u32; 8]) -> [u32; 8] {
    parent_output(left_cv, right_cv).chaining_value()
}

pub struct Blake3 {
    chunk: ChunkState,
    cv_stack: Vec<[u32; 8]>,
}

impl Default for Blake3 {
    fn default() -> Self {
        Self::new()
    }
}

impl Blake3 {
    pub fn new() -> Self {
        Blake3 {
            chunk: ChunkState::new(0),
            cv_stack: Vec::new(),
        }
    }
    fn add_chunk_cv(&mut self, mut cv: [u32; 8], total_chunks: u64) {
        let mut n = total_chunks;
        while n & 1 == 0 {
            let left = self.cv_stack.pop().expect("cv stack underflow");
            cv = parent_cv(left, cv);
            n >>= 1;
        }
        self.cv_stack.push(cv);
    }
    pub fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.chunk.len() == CHUNK_LEN {
                let cv = self.chunk.output().chaining_value();
                let total = self.chunk.chunk_counter + 1;
                self.add_chunk_cv(cv, total);
                self.chunk = ChunkState::new(total);
            }
            let want = CHUNK_LEN - self.chunk.len();
            let take = want.min(input.len());
            self.chunk.update(&input[..take]);
            input = &input[take..];
        }
    }
    pub fn finalize(&self) -> [u8; 32] {
        let mut out = self.chunk.output();
        let mut parent_nodes_remaining = self.cv_stack.len();
        while parent_nodes_remaining > 0 {
            parent_nodes_remaining -= 1;
            out = parent_output(self.cv_stack[parent_nodes_remaining], out.chaining_value());
        }
        out.root_bytes()
    }
}

pub fn blake3_hex(data: &[u8]) -> String {
    let mut h = Blake3::new();
    h.update(data);
    hex(&h.finalize())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Full-file BLAKE3 (hex). Reads in 256 KiB blocks.
pub fn hash_file_blake3(path: &Path) -> std::io::Result<String> {
    let mut f = open_regular_file(path)?;
    let mut h = Blake3::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

/// Sample hash: size + head/middle/tail 64 KiB each. Cheap candidate filter
/// before a full hash; equal sample hashes still need full confirmation.
pub fn sample_hash(path: &Path, size: u64) -> std::io::Result<String> {
    const SAMPLE: u64 = 64 * 1024;
    let mut f = open_regular_file(path)?;
    let mut h = Blake3::new();
    h.update(&size.to_le_bytes());
    if size <= SAMPLE * 3 {
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        h.update(&buf);
    } else {
        for offset in [0, size / 2 - SAMPLE / 2, size - SAMPLE] {
            f.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; SAMPLE as usize];
            f.read_exact(&mut buf)?;
            h.update(&buf);
        }
    }
    Ok(hex(&h.finalize()))
}

// ---------------------------------------------------------------- SHA-256
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total: 0,
        }
    }
    pub fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            self.state[0],
            self.state[1],
            self.state[2],
            self.state[3],
            self.state[4],
            self.state[5],
            self.state[6],
            self.state[7],
        );
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }
    pub fn hex_digest(mut self) -> String {
        let bit_len = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buf_len != 56 {
            self.update(&[0]);
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        self.state.iter().map(|s| format!("{s:08x}")).collect()
    }
}

pub fn hash_file_sha256(path: &Path) -> std::io::Result<String> {
    let mut f = open_regular_file(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.hex_digest())
}

// ---------------------------------------------------------------- hash cache
/// On-disk cache: path -> (size, mtime, ctime, inode, blake3). A hit
/// requires every metadata field to match, including nanosecond mtime
/// and ctime: rewriting a file in place and restoring its mtime to the
/// same second (or even the same nanosecond) still changes ctime, so a
/// stale hash is never served. Old cache files without the new fields
/// deserialize with zeros and simply miss.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub size: u64,
    pub mtime: i64,
    #[serde(default)]
    pub mtime_nanos: i64,
    #[serde(default)]
    pub ctime: i64,
    #[serde(default)]
    pub ctime_nanos: i64,
    pub inode: u64,
    /// 장치 번호. inode는 장치 안에서만 유일하므로 함께 본다.
    /// 옛 캐시 파일에는 없어 0으로 읽히고, 실제 장치 번호와 달라
    /// 자연히 캐시 미스가 된다.
    #[serde(default)]
    pub dev: u64,
    pub hash: String,
}

/// Cache identity of one file version.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileStamp {
    pub size: u64,
    pub mtime: i64,
    pub mtime_nanos: i64,
    pub ctime: i64,
    pub ctime_nanos: i64,
    pub inode: u64,
    pub dev: u64,
}

impl FileStamp {
    pub fn of(md: &fs::Metadata) -> Self {
        let (mtime, mtime_nanos) = mtime_parts(md);
        let (ctime, ctime_nanos) = ctime_parts(md);
        FileStamp {
            size: md.len(),
            mtime,
            mtime_nanos,
            ctime,
            ctime_nanos,
            inode: inode_of(md),
            dev: dev_of(md),
        }
    }
    /// 경로의 현재 스탬프. 심볼릭 링크면 대상 파일의 스탬프를 쓴다
    /// (링크 자체 메타데이터는 대상 내용이 바뀌어도 그대로라
    /// 낡은 해시 캐시를 부른다).
    pub fn of_path(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|md| Self::of(&md))
    }
}

#[derive(Default)]
pub struct HashCache {
    map: HashMap<String, CacheEntry>,
    dirty: bool,
}

impl HashCache {
    pub fn load() -> Self {
        let path = cache_dir().join("hash-cache.json");
        let map = match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(map) => map,
                Err(_) => {
                    // 깨진 캐시는 옆으로 치워 두고 빈 캐시로 시작한다.
                    // (조용히 덮어쓰면 원인 파악이 안 된다.)
                    let aside = cache_dir().join(format!(
                        "hash-cache.json.corrupt-{}",
                        now_secs()
                    ));
                    let _ = fs::rename(&path, &aside);
                    HashMap::new()
                }
            },
            Err(_) => HashMap::new(),
        };
        HashCache { map, dirty: false }
    }
    pub fn get(&self, path: &Path, stamp: &FileStamp) -> Option<String> {
        let e = self.map.get(&path.to_string_lossy().into_owned())?;
        if e.size == stamp.size
            && e.mtime == stamp.mtime
            && e.mtime_nanos == stamp.mtime_nanos
            && e.ctime == stamp.ctime
            && e.ctime_nanos == stamp.ctime_nanos
            && e.inode == stamp.inode
            && e.dev == stamp.dev
        {
            Some(e.hash.clone())
        } else {
            None
        }
    }
    pub fn put(&mut self, path: &Path, stamp: &FileStamp, hash: String) {
        self.map.insert(
            path.to_string_lossy().into_owned(),
            CacheEntry {
                size: stamp.size,
                mtime: stamp.mtime,
                mtime_nanos: stamp.mtime_nanos,
                ctime: stamp.ctime,
                ctime_nanos: stamp.ctime_nanos,
                inode: stamp.inode,
                dev: stamp.dev,
                hash,
            },
        );
        self.dirty = true;
    }
    pub fn save(&self) {
        if !self.dirty {
            return;
        }
        let dir = cache_dir();
        if let Ok(text) = serde_json::to_string(&self.map) {
            let _ = write_file_atomic(&dir.join("hash-cache.json"), text.as_bytes());
        }
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(unix)]
pub fn dev_of(md: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.dev()
}
#[cfg(not(unix))]
pub fn dev_of(_md: &fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
pub fn inode_of(md: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.ino()
}
#[cfg(not(unix))]
pub fn inode_of(_md: &fs::Metadata) -> u64 {
    0
}

// ---------------------------------------------------------------- trash / copy
fn trash_files_dir() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share")
        });
    base.join("Trash/files")
}

/// Percent-encode a path for a `.trashinfo` `Path=` line (freedesktop
/// trash spec: everything except unreserved chars and `/`).
fn trashinfo_encode(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_encoded_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn trashinfo_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Snapshot of trashinfo file names currently in the trash, so a file
/// trashed via `gio` can be located afterwards.
fn trash_info_names() -> std::collections::HashSet<String> {
    let info_dir = trash_files_dir()
        .parent()
        .map(|p| p.join("info"))
        .unwrap_or_else(|| trash_files_dir().join("info"));
    fs::read_dir(&info_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// After `gio trash`, find where `original` landed by scanning new
/// `.trashinfo` files whose `Path=` matches. Returns the trashed path.
fn find_trashed(original_abs: &Path, before: &std::collections::HashSet<String>) -> Option<PathBuf> {
    let files_dir = trash_files_dir();
    let info_dir = files_dir.parent().map(|p| p.join("info"))?;
    let want = original_abs.as_os_str().as_encoded_bytes();
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(&info_dir).ok()?.filter_map(|e| e.ok()) {
        let info_name = entry.file_name().to_string_lossy().into_owned();
        if before.contains(&info_name) || !info_name.ends_with(".trashinfo") {
            continue;
        }
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        let Some(recorded) = text.lines().find_map(|l| l.strip_prefix("Path=")) else {
            continue;
        };
        if trashinfo_decode(recorded.trim()) != want {
            continue;
        }
        let dest = files_dir.join(info_name.trim_end_matches(".trashinfo"));
        if dest.symlink_metadata().is_ok() {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| mtime >= *t).unwrap_or(true) {
                best = Some((mtime, dest));
            }
        }
    }
    best.map(|(_, d)| d)
}

/// Move one file/folder to the desktop trash. Prefers `gio trash`; the
/// fallback writes a `.trashinfo` next to the moved item. Never deletes.
/// Returns (size, where it landed in the trash) so the move can be
/// undone; the destination is `None` only if it could not be located.
pub fn trash_one_dest(path: &Path) -> Result<(u64, Option<PathBuf>), String> {
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let abs = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|d| d.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let before = trash_info_names();
    if let Ok(out) = std::process::Command::new("gio")
        .arg("trash")
        .arg("--")
        .arg(path)
        .output()
    {
        if out.status.success() && path.symlink_metadata().is_err() {
            return Ok((size, find_trashed(&abs, &before)));
        }
    }
    let dir = trash_files_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let info_dir = dir
        .parent()
        .map(|p| p.join("info"))
        .unwrap_or_else(|| dir.join("info"));
    let _ = fs::create_dir_all(&info_dir);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    // 목적지 이름과 trashinfo를 create_new로 먼저 예약한다. 확인 후
    // 이동 사이에 같은 이름이 생겨 덮어쓰는 경합을 막는다.
    let mut dest = dir.join(&name);
    let mut n = 2;
    let info_text = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        trashinfo_encode(&abs),
        crate::renamer::format_date(now_secs(), "%Y-%m-%dT%H:%M:%S")
    );
    loop {
        let info_path = info_dir.join(format!(
            "{}.trashinfo",
            dest.file_name().unwrap().to_string_lossy()
        ));
        let reserved = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
            .and_then(|mut f| f.write_all(info_text.as_bytes()));
        match reserved {
            Ok(()) => {
                // dest 자리도 예약한다(빈 파일). move_file의 rename이
                // 이 예약 파일을 교체하므로 남의 파일을 덮지 않는다.
                match fs::OpenOptions::new().write(true).create_new(true).open(&dest) {
                    Ok(_) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let _ = fs::remove_file(&info_path);
                        dest = dir.join(format!("{name} ({n})"));
                        n += 1;
                        if n > 10_000 {
                            return Err("휴지통 목적지 이름을 만들 수 없습니다".to_string());
                        }
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&info_path);
                        return Err(e.to_string());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                dest = dir.join(format!("{name} ({n})"));
                n += 1;
                if n > 10_000 {
                    return Err("휴지통 목적지 이름을 만들 수 없습니다".to_string());
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    if let Err(e) = move_file(path, &dest) {
        // 예약 파일 정리 (원본은 그대로 남아 있다)
        let _ = fs::remove_file(&dest);
        let _ = fs::remove_file(info_dir.join(format!(
            "{}.trashinfo",
            dest.file_name().unwrap().to_string_lossy()
        )));
        return Err(e);
    }
    Ok((size, Some(dest)))
}

pub fn trash_one(path: &Path) -> Result<u64, String> {
    trash_one_dest(path).map(|(size, _)| size)
}

pub fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Cross-device: copy to a safe temp file, verify size, fsync,
            // rename, only then remove the source. No partial destination
            // remains, and a pre-planted symlink at a predictable temp
            // name can never redirect the copy.
            let parent = to.parent().unwrap_or_else(|| Path::new("."));
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let (tmp, mut dst) = create_temp_file(parent, ".omafiletools-tmp")
                .map_err(|e| e.to_string())?;
            let copied = (|| -> Result<(), String> {
                let mut src = open_regular_file(from).map_err(|e| e.to_string())?;
                let n = std::io::copy(&mut src, &mut dst).map_err(|e| e.to_string())?;
                dst.sync_all().map_err(|e| e.to_string())?;
                drop(dst);
                let want = fs::metadata(from).map(|m| m.len()).unwrap_or(0);
                if n != want {
                    return Err(format!("copy size mismatch: {n} != {want}"));
                }
                fs::rename(&tmp, to).map_err(|e| e.to_string())
            })();
            if copied.is_err() {
                let _ = fs::remove_file(&tmp);
                return copied;
            }
            fs::remove_file(from).map_err(|e| e.to_string())
        }
    }
}

/// Atomic copy: write temp file in the destination folder, verify BLAKE3,
/// fsync, rename over the destination, preserve mtime + permissions.
/// Refuses when the destination (or its parent chain inside `dst_root`)
/// is a symlink escaping `dst_root`. The temp file is created with
/// O_CREAT|O_EXCL under an unpredictable name, so a pre-planted symlink
/// can never redirect the copy onto another file.
pub fn copy_atomic(src: &Path, dst: &Path, dst_root: &Path) -> Result<u64, String> {
    copy_atomic_inner(src, dst, dst_root, false).map(|(n, _)| n)
}

/// `copy_atomic`과 같지만, 목적지에 기존 파일이 있으면 덮어쓰기 전에
/// 같은 폴더의 백업 이름으로 옮겨 두고 그 경로를 돌려준다. 호출자가
/// 백업을 휴지통으로 보내면 덮어쓰기를 되돌릴 수 있다. 새 파일 설치에
/// 실패하면 백업을 원래 자리로 되돌린다.
pub fn copy_atomic_with_backup(
    src: &Path,
    dst: &Path,
    dst_root: &Path,
) -> Result<(u64, Option<PathBuf>), String> {
    copy_atomic_inner(src, dst, dst_root, true)
}

fn copy_atomic_inner(
    src: &Path,
    dst: &Path,
    dst_root: &Path,
    backup_existing: bool,
) -> Result<(u64, Option<PathBuf>), String> {
    check_no_symlink_escape(dst, dst_root)?;
    if dst.is_dir() && !dst.is_symlink() {
        return Err("destination is a folder".to_string());
    }
    // 목적지가 특수 파일(FIFO 등)이면 교체하지 않는다.
    if let Ok(md) = fs::symlink_metadata(dst) {
        if !md.is_file() && !md.file_type().is_symlink() {
            return Err(format!(
                "목적지가 일반 파일이 아닙니다: {}",
                dst.display()
            ));
        }
    }
    let parent = dst
        .parent()
        .ok_or_else(|| "destination has no parent folder".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    check_no_symlink_escape(dst, dst_root)?;
    let (tmp, mut output) =
        create_temp_file(parent, ".omafiletools-copy").map_err(|e| e.to_string())?;
    let result = (|| -> Result<(u64, Option<PathBuf>), String> {
        let mut input = open_regular_file(src).map_err(|e| format!("{}: {e}", src.display()))?;
        let src_len = input.metadata().map(|m| m.len()).unwrap_or(0);
        let mut hasher = Blake3::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = input.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            total += n as u64;
        }
        if total != src_len {
            return Err(format!(
                "복사 중 원본 크기가 바뀌었습니다 ({src_len} -> {total}바이트)"
            ));
        }
        output.sync_all().map_err(|e| e.to_string())?;
        drop(output);
        let written = hash_file_blake3(&tmp).map_err(|e| e.to_string())?;
        if written != hex(&hasher.finalize()) {
            return Err("copy verification failed (hash mismatch)".to_string());
        }
        // 기존 목적지를 백업 이름으로 비켜 둔 뒤 새 파일을 설치한다.
        let mut backup: Option<PathBuf> = None;
        if backup_existing && fs::symlink_metadata(dst).is_ok() {
            let (reserved, _f) = create_temp_file(parent, ".omafiletools-backup")
                .map_err(|e| e.to_string())?;
            // 예약 파일을 우리 백업 자리로 쓴다: rename이 예약 파일을
            // 교체하므로 남의 파일을 덮지 않는다.
            match fs::rename(dst, &reserved) {
                Ok(()) => backup = Some(reserved),
                Err(e) => {
                    let _ = fs::remove_file(&reserved);
                    return Err(format!("기존 파일을 백업으로 옮길 수 없습니다: {e}"));
                }
            }
        }
        if let Err(e) = fs::rename(&tmp, dst) {
            // 설치 실패: 백업을 원래 자리로 되돌린다.
            if let Some(b) = &backup {
                let _ = fs::rename(b, dst);
            }
            return Err(e.to_string());
        }
        sync_dir(parent);
        // Preserve permissions + mtime (best effort, no external `touch`).
        if let Ok(md) = fs::metadata(src) {
            let _ = fs::set_permissions(dst, md.permissions());
            if let Ok(mtime) = md.modified() {
                let _ = filetime_set(dst, mtime);
            }
        }
        Ok((total, backup))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn filetime_set(path: &Path, t: std::time::SystemTime) -> std::io::Result<()> {
    // utimensat via libc; AT_SYMLINK_NOFOLLOW not needed for regular files.
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs() as i64, d.subsec_nanos() as i64))
        .unwrap_or((0, 0));
    let times = [
        libc::timespec {
            tv_sec: secs.0,
            tv_nsec: secs.1,
        },
        libc::timespec {
            tv_sec: secs.0,
            tv_nsec: secs.1,
        },
    ];
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// True when any existing component of `dst` below `root` is a symlink, or
/// the canonical destination parent escapes the canonical root.
pub fn check_no_symlink_escape(dst: &Path, root: &Path) -> Result<(), String> {
    let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut cur = root.to_path_buf();
    if let Ok(rel) = dst.strip_prefix(root) {
        for part in rel.components() {
            cur.push(part);
            if let Ok(md) = fs::symlink_metadata(&cur) {
                if md.file_type().is_symlink() {
                    // A symlinked final file is replaced by rename, which is
                    // safe; a symlinked directory component escapes the root.
                    if cur != dst {
                        return Err(format!(
                            "destination path crosses a symlink: {}",
                            cur.display()
                        ));
                    }
                }
            }
        }
    }
    if let Some(parent) = dst.parent() {
        if parent.exists() {
            if let Ok(canon) = fs::canonicalize(parent) {
                if !canon.starts_with(&root_canon) {
                    return Err(format!(
                        "destination escapes the target folder: {}",
                        dst.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- history / errors
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub ts: i64,
    /// compare | dupe | renamer | system
    pub tool: String,
    pub action: String,
    pub detail: String,
    pub ok: bool,
    /// Undo payload for renamer/dupe batches: (from, to) pairs; empty else.
    #[serde(default)]
    pub pairs: Vec<(String, String)>,
}

/// 로그 파일에 한 줄 추가한다. 로그 경로가 FIFO 등 특수 파일로
/// 바뀌어 있으면 열기에서 멈추지 않고 조용히 포기한다.
fn append_line(path: &Path, line: &str) {
    if let Ok(md) = fs::symlink_metadata(path) {
        if !md.is_file() {
            return;
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    if let Ok(mut f) = opts.open(path) {
        if f.metadata().map(|m| m.is_file()).unwrap_or(false) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn history_path() -> PathBuf {
    data_dir().join("history.jsonl")
}

pub fn append_history(entry: &HistoryEntry) {
    let dir = data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(line) = serde_json::to_string(entry) {
        append_line(&history_path(), &line);
    }
    if !entry.ok {
        append_error_log(&format!(
            "[{}] {} {}: {}",
            entry.ts, entry.tool, entry.action, entry.detail
        ));
    }
}

pub fn read_history(limit: usize) -> Vec<HistoryEntry> {
    let text = fs::read_to_string(history_path()).unwrap_or_default();
    let mut out: Vec<HistoryEntry> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    out.reverse();
    out.truncate(limit);
    out
}

pub fn error_log_path() -> PathBuf {
    data_dir().join("errors.log")
}

pub fn append_error_log(line: &str) {
    let dir = data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    append_line(&error_log_path(), line);
}

/// Copy the error log to `dest` (export). Returns bytes written.
pub fn export_error_log(dest: &Path) -> Result<u64, String> {
    let src = error_log_path();
    if !src.exists() {
        fs::write(dest, "").map_err(|e| e.to_string())?;
        return Ok(0);
    }
    fs::copy(&src, dest).map_err(|e| e.to_string())
}

pub fn wildcard_match(pat: &str, text: &str) -> bool {
    // Iterative glob match (`*` any run, `?` one char); linear-ish, no
    // exponential backtracking on adversarial patterns.
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ---------------------------------------------------------- EXIF 방향
// 휴대전화 사진은 픽셀이 옆으로 누운 채 EXIF Orientation 태그로만
// 표시 방향을 알리는 경우가 흔하다. 방향을 적용하지 않으면 같은
// 사진의 갤러리 내보내기본(방향이 픽셀에 구워진 본)과 유사 사진·
// 이미지 비교·썸네일에서 서로 다른 사진처럼 보인다.

/// JPEG 앞부분 버퍼에서 EXIF Orientation(1~8)을 읽는다. 없으면 1.
pub fn jpeg_exif_orientation(buf: &[u8]) -> u16 {
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return 1;
    }
    let mut pos = 2usize;
    while pos + 4 <= buf.len() {
        if buf[pos] != 0xFF {
            return 1;
        }
        let marker = buf[pos + 1];
        if marker == 0xDA {
            return 1; // SOS: 메타데이터 끝
        }
        let seg_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        if seg_len < 2 {
            return 1;
        }
        let data_start = pos + 4;
        let data_end = (pos + 2 + seg_len).min(buf.len());
        if marker == 0xE1
            && buf.get(data_start..data_start + 6) == Some(b"Exif\0\0".as_slice())
        {
            return buf
                .get(data_start + 6..data_end)
                .map(tiff_orientation)
                .unwrap_or(1);
        }
        pos += 2 + seg_len;
    }
    1
}

fn tiff_orientation(tiff: &[u8]) -> u16 {
    if tiff.len() < 8 {
        return 1;
    }
    let little = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return 1,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let b = tiff.get(off..off + 2)?;
        Some(if little {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let b = tiff.get(off..off + 4)?;
        Some(if little {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    if u16_at(2) != Some(42) {
        return 1;
    }
    let Some(ifd0) = u32_at(4).map(|o| o as usize) else {
        return 1;
    };
    let Some(count) = u16_at(ifd0).map(|c| c as usize) else {
        return 1;
    };
    for i in 0..count {
        let e = ifd0 + 2 + i * 12;
        if u16_at(e) == Some(0x0112) {
            // SHORT 1개: 값 필드 앞 2바이트에 들어 있다.
            if let Some(v) = u16_at(e + 8) {
                if (1..=8).contains(&v) {
                    return v;
                }
            }
            return 1;
        }
    }
    1
}

/// 파일의 EXIF Orientation(1~8). JPEG가 아니거나 태그가 없으면 1.
pub fn exif_orientation(path: &Path) -> u16 {
    let Ok(mut f) = open_regular_file(path) else {
        return 1;
    };
    let mut buf = vec![0u8; 512 * 1024];
    let Ok(n) = f.read(&mut buf) else {
        return 1;
    };
    buf.truncate(n);
    jpeg_exif_orientation(&buf)
}

/// EXIF Orientation을 픽셀에 적용해 표시 방향대로 돌린 이미지를 돌려준다.
pub fn orient_image(img: image::DynamicImage, orientation: u16) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.fliph().rotate270(),
        6 => img.rotate90(),
        7 => img.fliph().rotate90(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// 투명 픽셀을 흰 배경에 합성한다. 알파를 무시하고 RGB만 보면
/// 투명 영역(대개 검정)이 흰 배경본과 전혀 다르게 해시된다.
pub fn flatten_alpha_white(img: &image::DynamicImage) -> image::DynamicImage {
    let rgba = img.to_rgba8();
    if rgba.pixels().all(|p| p.0[3] == 255) {
        return img.clone();
    }
    let mut out = image::RgbImage::new(rgba.width(), rgba.height());
    for (dst, src) in out.pixels_mut().zip(rgba.pixels()) {
        let a = src.0[3] as u32;
        for c in 0..3 {
            dst.0[c] = ((src.0[c] as u32 * a + 255 * (255 - a)) / 255) as u8;
        }
    }
    image::DynamicImage::ImageRgb8(out)
}
