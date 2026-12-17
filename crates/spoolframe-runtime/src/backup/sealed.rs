//! `backup.sealed` (RFC-012): a backup's contents, encrypted under a key
//! made from its password. Only this server opens it: no zip tool does.
//!
//! The layout, version 1, every number big-endian:
//!
//! | Bytes | Holds |
//! |---|---|
//! | 8 | [`MAGIC`], `SFBACKUP` |
//! | 2 | the format version, 1 |
//! | 4 | Argon2id's memory, in KiB |
//! | 4 | Argon2id's passes |
//! | 4 | Argon2id's lanes |
//! | 4 | the chunk size, [`CHUNK`] |
//! | 16 | the salt, random for each backup |
//! | … | the chunks |
//!
//! The key is Argon2id (version 0x13) of the password and the salt, 32
//! bytes. Each chunk is [`CHUNK`] bytes of the contents, the last one
//! fewer (perhaps none), sealed with AES-256-GCM-SIV and its 16-byte tag.
//! The whole header is every chunk's associated data, so a changed
//! setting or salt opens nothing. A chunk's nonce is its number (8
//! bytes), three zero bytes, and 1 on the last chunk, else 0: a chunk
//! dropped, moved or cut off, or the file cut at a chunk's end, fails
//! its tag. The salt makes each backup's key its own, so a chunk of one
//! backup does not open in another, even under the same password.
//!
//! Every later server keeps reading this version.

use std::io::{self, BufRead, BufReader, Read, Write};

use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use zeroize::Zeroizing;

/// The file's first bytes.
pub const MAGIC: &[u8; 8] = b"SFBACKUP";

/// The format version this server writes.
pub const VERSION: u16 = 1;

/// How much of the contents one chunk seals: 64 KiB.
pub const CHUNK: usize = 64 * 1024;

const SALT_LEN: usize = 16;
const TAG_LEN: usize = 16;

/// The header's length in version 1.
pub const HEADER_LEN: usize = 8 + 2 + 4 * 4 + SALT_LEN;

/// The most a file may ask Argon2id for: 512 MiB of memory, 8 passes, 8
/// lanes. A file is anyone's, and opening it must not take a small
/// machine's memory or minutes of its time; this is twice what a backup
/// is made with ([`KdfParams::RECOMMENDED`]), and more passes.
const MAX_MEMORY_KIB: u32 = 512 * 1024;
const MAX_PASSES: u32 = 8;
const MAX_LANES: u32 = 8;

/// Argon2id's settings for a backup's key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdfParams {
    /// Memory, in KiB.
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

impl KdfParams {
    /// What a backup is made with: 256 MiB, 3 passes, 1 lane (RFC-012).
    /// Each guess at the password then costs a quarter of a gigabyte for
    /// a second or so; OWASP's floor for Argon2id is 19 MiB and 2 passes.
    pub const RECOMMENDED: Self = Self {
        memory_kib: 256 * 1024,
        passes: 3,
        lanes: 1,
    };

    /// Cheap, for tests only: a file says what it was made with, so a
    /// test's backup opens like any other.
    pub const TEST: Self = Self {
        memory_kib: 64,
        passes: 1,
        lanes: 1,
    };

    fn check(self) -> Result<argon2::Params, SealError> {
        if self.memory_kib > MAX_MEMORY_KIB || self.passes > MAX_PASSES || self.lanes > MAX_LANES {
            return Err(SealError::Settings);
        }
        argon2::Params::new(self.memory_kib, self.passes, self.lanes, Some(32))
            .map_err(|_| SealError::Settings)
    }
}

/// Why a sealed backup did not open.
#[derive(Debug, thiserror::Error)]
pub enum SealError {
    #[error("cannot read or write the backup: {0}")]
    Io(#[from] io::Error),
    #[error("this is not a Spoolframe backup")]
    NotABackup,
    #[error(
        "this backup is format version {0}, which this server does not know: \
         restore it with a newer spoolframe-server"
    )]
    UnknownVersion(u16),
    #[error("this backup's key settings are not ones this server accepts; the file is damaged")]
    Settings,
    #[error("the password is wrong, or the backup is damaged")]
    WrongPasswordOrDamaged,
    #[error("the backup is damaged (part {chunk} does not open)")]
    Damaged { chunk: u64 },
    #[error("the backup is cut short")]
    Truncated,
    #[error("the backup is too large to seal")]
    TooLarge,
    /// No salt for a new backup's key: nothing was sealed.
    #[error(transparent)]
    NoRandomness(#[from] crate::files::NoRandomness),
}

/// The header, as written and read.
#[derive(Debug, Clone, Copy)]
struct Header {
    params: KdfParams,
    salt: [u8; SALT_LEN],
}

impl Header {
    fn bytes(&self) -> [u8; HEADER_LEN] {
        let mut out = [0; HEADER_LEN];
        out[..8].copy_from_slice(MAGIC);
        out[8..10].copy_from_slice(&VERSION.to_be_bytes());
        out[10..14].copy_from_slice(&self.params.memory_kib.to_be_bytes());
        out[14..18].copy_from_slice(&self.params.passes.to_be_bytes());
        out[18..22].copy_from_slice(&self.params.lanes.to_be_bytes());
        out[22..26].copy_from_slice(&(CHUNK as u32).to_be_bytes());
        out[26..].copy_from_slice(&self.salt);
        out
    }

    fn read(r: &mut impl Read) -> Result<([u8; HEADER_LEN], Self), SealError> {
        let mut magic = [0; 8];
        read_exact_or(r, &mut magic, SealError::NotABackup)?;
        if &magic != MAGIC {
            return Err(SealError::NotABackup);
        }
        let mut version = [0; 2];
        read_exact_or(r, &mut version, SealError::Truncated)?;
        let version = u16::from_be_bytes(version);
        if version != VERSION {
            return Err(SealError::UnknownVersion(version));
        }
        let mut rest = [0; HEADER_LEN - 10];
        read_exact_or(r, &mut rest, SealError::Truncated)?;
        let word = |at: usize| u32::from_be_bytes(rest[at..at + 4].try_into().expect("4 bytes"));
        if word(12) as usize != CHUNK {
            return Err(SealError::Settings);
        }
        let header = Self {
            params: KdfParams {
                memory_kib: word(0),
                passes: word(4),
                lanes: word(8),
            },
            salt: rest[16..].try_into().expect("16 bytes"),
        };
        // Every field is checked or kept, so it writes the bytes read.
        Ok((header.bytes(), header))
    }

    /// The key this header and `password` make.
    fn key(&self, password: &[u8]) -> Result<LessSafeKey, SealError> {
        let argon = argon2::Argon2::new(
            argon2::Algorithm::Argon2id,
            argon2::Version::V0x13,
            self.params.check()?,
        );
        let mut key = Zeroizing::new([0u8; 32]);
        argon
            .hash_password_into(password, &self.salt, key.as_mut())
            .map_err(|_| SealError::Settings)?;
        let key = UnboundKey::new(&AES_256_GCM_SIV, key.as_ref()).expect("a 32-byte key");
        Ok(LessSafeKey::new(key))
    }
}

fn read_exact_or(r: &mut impl Read, buf: &mut [u8], short: SealError) -> Result<(), SealError> {
    r.read_exact(buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => short,
        _ => SealError::Io(e),
    })
}

fn nonce(chunk: u64, last: bool) -> Nonce {
    let mut bytes = [0u8; NONCE_LEN];
    bytes[..8].copy_from_slice(&chunk.to_be_bytes());
    bytes[11] = u8::from(last);
    Nonce::assume_unique_for_key(bytes)
}

/// A backup's key, made from its password, and the header that says how:
/// made before anything is read, so the slow, memory-hungry step comes
/// before any of the server's state is copied out in the clear.
pub struct SealKey {
    key: LessSafeKey,
    header: [u8; HEADER_LEN],
}

impl SealKey {
    /// The key for a new backup under `password`, made with `params` and
    /// a new random salt.
    pub fn derive(password: &[u8], params: KdfParams) -> Result<Self, SealError> {
        let mut salt = [0; SALT_LEN];
        crate::files::fill_random(&mut salt)?;
        let header = Header { params, salt };
        let key = header.key(password)?;
        Ok(Self {
            key,
            header: header.bytes(),
        })
    }
}

/// Seals what is written to it into `W`: the header first, then each
/// chunk as it fills. [`SealWriter::finish`] seals the last one; a writer
/// dropped without it leaves a file that never opens.
pub struct SealWriter<W: Write> {
    out: W,
    key: LessSafeKey,
    header: [u8; HEADER_LEN],
    /// The chunk being filled, with room for its tag. Zeroized: it holds
    /// the contents in the clear.
    buf: Zeroizing<Vec<u8>>,
    chunk: u64,
}

impl<W: Write> SealWriter<W> {
    /// Begin a sealed backup in `out` under a key made already.
    pub fn with_key(mut out: W, key: SealKey) -> Result<Self, SealError> {
        let SealKey { key, header } = key;
        out.write_all(&header)?;
        Ok(Self {
            out,
            key,
            header,
            buf: Zeroizing::new(Vec::with_capacity(CHUNK + TAG_LEN)),
            chunk: 0,
        })
    }

    fn seal(&mut self, last: bool) -> io::Result<()> {
        let nonce = nonce(self.chunk, last);
        self.key
            .seal_in_place_append_tag(nonce, Aad::from(&self.header), &mut *self.buf)
            .map_err(|_| io::Error::other("cannot seal a chunk"))?;
        self.out.write_all(&self.buf)?;
        self.buf.clear();
        self.chunk = self
            .chunk
            .checked_add(1)
            .ok_or_else(|| io::Error::other(SealError::TooLarge.to_string()))?;
        Ok(())
    }

    /// Seal the last chunk and give back the writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.seal(true)?;
        self.out.flush()?;
        // `Drop` is not implemented, so the writer can be moved out.
        Ok(self.out)
    }
}

impl<W: Write> Write for SealWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        // A full chunk is sealed only once more follows: the last one is
        // sealed as the last by `finish`.
        if self.buf.len() == CHUNK {
            self.seal(false)?;
        }
        let n = data.len().min(CHUNK - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Open the sealed backup in `input` with `password`, writing its
/// contents to `out` chunk by chunk.
/// A chunk is written only once its tag has checked, but a later chunk
/// may still fail: `out` must be a scratch file the caller throws away
/// on an error, never anything kept.
pub fn open_into(input: impl Read, password: &[u8], out: &mut impl Write) -> Result<(), SealError> {
    let mut input = BufReader::with_capacity(CHUNK + TAG_LEN, input);
    let (header_bytes, header) = Header::read(&mut input)?;
    let key = header.key(password)?;
    let mut buf = Zeroizing::new(vec![0u8; CHUNK + TAG_LEN]);
    let mut chunk: u64 = 0;
    loop {
        let len = read_full(&mut input, &mut buf)?;
        // A chunk shorter than a full one is the last; so is a full one
        // the file ends after.
        let last = len < buf.len() || input.fill_buf()?.is_empty();
        if len < TAG_LEN {
            return Err(SealError::Truncated);
        }
        // A file cut at a chunk's end leaves a middle chunk read as the
        // last: one that opens as a middle chunk says so.
        let cut = last && len == buf.len() && {
            let mut copy = Zeroizing::new(buf[..len].to_vec());
            key.open_in_place(nonce(chunk, false), Aad::from(&header_bytes), &mut copy)
                .is_ok()
        };
        if cut {
            return Err(SealError::Truncated);
        }
        let opened = key
            .open_in_place(
                nonce(chunk, last),
                Aad::from(&header_bytes),
                &mut buf[..len],
            )
            .map_err(|_| match chunk {
                0 => SealError::WrongPasswordOrDamaged,
                _ => SealError::Damaged { chunk },
            })?;
        out.write_all(opened)?;
        if last {
            return Ok(());
        }
        chunk += 1;
    }
}

/// Fill `buf` from `r` as far as it goes: less only at the end.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &[u8] = b"long enough password";

    fn seal(contents: &[u8], password: &[u8]) -> Vec<u8> {
        let key = SealKey::derive(password, KdfParams::TEST).unwrap();
        let mut writer = SealWriter::with_key(Vec::new(), key).unwrap();
        // In odd pieces, as a zip writer writes.
        for piece in contents.chunks(1000) {
            writer.write_all(piece).unwrap();
        }
        writer.finish().unwrap()
    }

    fn open(sealed: &[u8], password: &[u8]) -> Result<Vec<u8>, SealError> {
        let mut out = Vec::new();
        open_into(sealed, password, &mut out)?;
        Ok(out)
    }

    /// Bytes that differ from chunk to chunk.
    fn contents(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// Where chunk `n` of a sealed file starts.
    fn chunk_at(n: usize) -> usize {
        HEADER_LEN + n * (CHUNK + TAG_LEN)
    }

    #[test]
    fn contents_of_several_chunks_open_as_they_were() {
        let data = contents(3 * CHUNK + 123);
        let sealed = seal(&data, PASSWORD);
        assert_eq!(sealed.len(), HEADER_LEN + data.len() + 4 * TAG_LEN);
        assert_eq!(open(&sealed, PASSWORD).unwrap(), data);
    }

    #[test]
    fn contents_of_whole_chunks_and_none_open_as_they_were() {
        for len in [0, CHUNK, 2 * CHUNK] {
            let data = contents(len);
            assert_eq!(
                open(&seal(&data, PASSWORD), PASSWORD).unwrap(),
                data,
                "{len}"
            );
        }
    }

    #[test]
    fn the_contents_are_not_in_the_clear() {
        let data = b"endpoint.key and a plex token".repeat(100);
        let sealed = seal(&data, PASSWORD);
        assert!(!sealed.windows(12).any(|w| w == b"endpoint.key"));
    }

    #[test]
    fn the_header_says_what_the_key_was_made_with() {
        let sealed = seal(b"x", PASSWORD);
        assert_eq!(&sealed[..8], MAGIC);
        assert_eq!(&sealed[8..10], &[0, 1]);
        assert_eq!(&sealed[10..14], &64u32.to_be_bytes());
        assert_eq!(&sealed[22..26], &(CHUNK as u32).to_be_bytes());
    }

    #[test]
    fn each_backup_has_its_own_salt() {
        let one = seal(b"same", PASSWORD);
        let two = seal(b"same", PASSWORD);
        assert_ne!(one[26..HEADER_LEN], two[26..HEADER_LEN]);
        assert_ne!(one[HEADER_LEN..], two[HEADER_LEN..]);
    }

    #[test]
    fn a_wrong_password_is_refused() {
        let sealed = seal(&contents(100), PASSWORD);
        assert!(matches!(
            open(&sealed, b"another password"),
            Err(SealError::WrongPasswordOrDamaged)
        ));
    }

    #[test]
    fn a_file_cut_short_is_refused() {
        let sealed = seal(&contents(3 * CHUNK + 10), PASSWORD);
        // At a chunk's end, and in the header, it says so.
        for len in [chunk_at(3), chunk_at(1), chunk_at(1) + 5, 20] {
            let result = open(&sealed[..len], PASSWORD);
            assert!(
                matches!(result, Err(SealError::Truncated)),
                "{len}: {result:?}"
            );
        }
        // Inside the last chunk, it is the last chunk damaged.
        assert!(open(&sealed[..sealed.len() - 1], PASSWORD).is_err());
    }

    #[test]
    fn chunks_in_another_order_are_refused() {
        let mut sealed = seal(&contents(3 * CHUNK + 10), PASSWORD);
        let (one, two) = (chunk_at(1), chunk_at(2));
        let first: Vec<u8> = sealed[one..two].to_vec();
        let second: Vec<u8> = sealed[two..chunk_at(3)].to_vec();
        sealed[one..two].copy_from_slice(&second);
        sealed[two..chunk_at(3)].copy_from_slice(&first);
        assert!(matches!(
            open(&sealed, PASSWORD),
            Err(SealError::Damaged { chunk: 1 })
        ));
    }

    #[test]
    fn a_dropped_chunk_is_refused() {
        let sealed = seal(&contents(3 * CHUNK + 10), PASSWORD);
        let mut dropped = sealed[..chunk_at(1)].to_vec();
        dropped.extend_from_slice(&sealed[chunk_at(2)..]);
        assert!(open(&dropped, PASSWORD).is_err());
    }

    #[test]
    fn a_flipped_byte_anywhere_is_refused() {
        let sealed = seal(&contents(2 * CHUNK + 10), PASSWORD);
        // The settings, the salt, the first chunk, a middle one, the last
        // tag.
        for at in [11, 30, HEADER_LEN + 5, chunk_at(1) + 7, sealed.len() - 1] {
            let mut flipped = sealed.clone();
            flipped[at] ^= 0x01;
            assert!(open(&flipped, PASSWORD).is_err(), "{at}");
        }
    }

    #[test]
    fn a_chunk_of_another_backup_is_refused_under_the_same_password() {
        let one = seal(&contents(2 * CHUNK + 10), PASSWORD);
        let mut two = seal(&contents(2 * CHUNK + 10), PASSWORD);
        two[chunk_at(1)..chunk_at(2)].copy_from_slice(&one[chunk_at(1)..chunk_at(2)]);
        assert!(matches!(
            open(&two, PASSWORD),
            Err(SealError::Damaged { chunk: 1 })
        ));
    }

    #[test]
    fn what_is_not_a_backup_is_named_so() {
        assert!(matches!(
            open(b"PK\x03\x04 a zip", PASSWORD),
            Err(SealError::NotABackup)
        ));
        let mut newer = seal(b"x", PASSWORD);
        newer[9] = 2;
        assert!(matches!(
            open(&newer, PASSWORD),
            Err(SealError::UnknownVersion(2))
        ));
    }

    /// What a backup is made with opens; a file asking for more than
    /// 512 MiB, 8 passes or 8 lanes does not, before any memory is taken.
    #[test]
    fn the_key_settings_a_file_may_ask_for_are_capped() {
        assert!(KdfParams::RECOMMENDED.check().is_ok());
        let at_most = KdfParams {
            memory_kib: 512 * 1024,
            passes: 8,
            lanes: 8,
        };
        assert!(at_most.check().is_ok());
        for over in [
            KdfParams {
                memory_kib: 512 * 1024 + 1,
                ..at_most
            },
            KdfParams {
                passes: 9,
                ..at_most
            },
            KdfParams {
                lanes: 9,
                ..at_most
            },
        ] {
            assert!(matches!(over.check(), Err(SealError::Settings)), "{over:?}");
        }
    }

    /// A file is anyone's: it cannot make a restore take all memory.
    #[test]
    fn a_file_asking_for_too_much_memory_is_refused_before_the_key() {
        let mut greedy = seal(b"x", PASSWORD);
        greedy[10..14].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(open(&greedy, PASSWORD), Err(SealError::Settings)));
    }
}
