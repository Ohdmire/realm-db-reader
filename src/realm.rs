use std::sync::Arc;
use std::{fmt::Debug, path::Path};

use byteorder::{ByteOrder, LittleEndian};
use memmap2::Mmap;
use tracing::instrument;

use crate::array::{Array, RealmRef};
use crate::traits::Node;
use crate::{Group, RealmFileError};

/// The header for a Realm file.
#[derive(Clone, Copy)]
pub(crate) struct Header {
    /// The two possible top references. Each element points to a [`crate::group::Group`].
    /// The least significant bit of flags indicates which of the two references is active.
    top_ref: [u64; 2],
    magic: [u8; 4],
    fmt_ver: [u8; 2],
    _reserved: u8,
    flags: u8,
}

impl Debug for Header {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Header")
            .field("top_ref", &self.top_ref)
            .field("fmt_ver", &self.fmt_ver)
            .field("flags", &self.flags)
            .finish()
    }
}

impl Header {
    const SIZE: usize = 24;
    const MAGIC: [u8; 4] = *b"T-DB";

    fn parse(buf: &[u8]) -> crate::RealmResult<Self> {
        if buf.len() < Self::SIZE {
            return Err(RealmFileError::InvalidRealmFile {
                reason: "file too small for Realm header".to_string(),
            });
        }

        let h = Header {
            top_ref: [
                LittleEndian::read_u64(&buf[0..8]),
                LittleEndian::read_u64(&buf[8..16]),
            ],
            magic: buf[16..20].try_into().unwrap(),
            fmt_ver: buf[20..22].try_into().unwrap(),
            _reserved: buf[22],
            flags: buf[23],
        };
        if h.magic != Self::MAGIC {
            return Err(RealmFileError::InvalidRealmFile {
                reason: "not a Realm file (magic mismatch)".to_string(),
            });
        }

        Ok(h)
    }

    /// Choose the active top ref using the switch bit (bit 0 of `flags`).
    pub(crate) fn current_top_ref(&self) -> RealmRef {
        let idx = (self.flags & 1) as usize;
        RealmRef::new(self.top_ref[idx] as usize)
    }

    fn is_encrypted(&self) -> bool {
        self.flags & 0x80 != 0
    }

    fn file_format_version(&self) -> (u8, u8) {
        (self.fmt_ver[0], self.fmt_ver[1])
    }
}

/// The header for a single node in a Realm file.
#[derive(Clone, Copy)]
pub(crate) struct NodeHeader {
    pub(crate) flags: u8,
    pub(crate) size: u32, // 24-bit little-endian count
}

impl Debug for NodeHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeHeader")
            .field("is_inner_btree", &self.is_inner_bptree())
            .field("has_refs", &self.has_refs())
            .field("context_flag", &self.context_flag())
            .field("width", &self.width())
            .field("size", &self.size)
            .finish()
    }
}

impl NodeHeader {
    pub(crate) const SIZE: usize = 8;
    pub(crate) const DUMMY_CHECKSUM: u32 = 0x4141_4141;

    /// Parse a node header from a buffer.
    ///
    /// Returns an error if the buffer is too small.
    ///
    /// Panics if the checksum is invalid.
    #[inline(always)]
    pub(crate) fn parse(buf: &[u8]) -> crate::RealmResult<Self> {
        if buf.len() < Self::SIZE {
            return Err(RealmFileError::InvalidRealmFile {
                reason: format!("buffer is too small to contain a node ({})", buf.len()),
            });
        }

        let checksum = LittleEndian::read_u32(&buf[0..4]);
        let flags = buf[4];
        let size = ((buf[5] as u32) << 16) | ((buf[6] as u32) << 8) | (buf[7] as u32);

        if checksum != Self::DUMMY_CHECKSUM {
            return Err(RealmFileError::InvalidRealmFile {
                reason: "invalid checksum".to_string(),
            });
        }

        Ok(Self { flags, size })
    }

    /// Returns true if the node is an inner B+Tree node.
    #[inline(always)]
    pub(crate) fn is_inner_bptree(&self) -> bool {
        self.flags & 0x80 != 0
    }

    /// Returns true if the node has references.
    #[inline(always)]
    pub(crate) fn has_refs(&self) -> bool {
        self.flags & 0x40 != 0
    }

    /// Returns true if the context flag is set.
    ///
    /// The meaning of this value varies by context.
    #[inline(always)]
    pub(crate) fn context_flag(&self) -> bool {
        self.flags & 0x20 != 0
    }

    #[inline(always)]
    fn width_scheme(&self) -> u8 {
        (self.flags & 0x18) >> 3
    }

    #[inline(always)]
    pub(crate) fn width(&self) -> u8 {
        (1 << (self.flags & 0x07)) >> 1
    }

    #[inline(always)]
    pub(crate) fn payload_len(&self) -> usize {
        let width = self.width() as u32;
        let num_bytes = match self.width_scheme() {
            0 => {
                // Current assumption is that size is at most 2^24 and that width is at most 64.
                // In that case the following will never overflow. (Assuming that size_t is at least 32 bits)
                assert!(self.size < 0x1000000);
                let num_bits = self.size * width;
                (num_bits + 7) >> 3
            }
            1 => self.size * width,
            2 => self.size,
            _ => {
                unreachable!("invalid width scheme");
            }
        };

        // Ensure 8-byte alignment
        // ((num_bytes + 7) & !7) as usize
        num_bytes as usize
    }
}

/// A reference to a Realm database.
pub struct Realm {
    mmap: Mmap,
    pub(crate) hdr: Header,
}

impl Debug for Realm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Realm").field("hdr", &self.hdr).finish()
    }
}

impl Realm {
    /// Open a Realm database.
    ///
    /// Returns an error if:
    /// - The header is invalid.
    /// - The file is encrypted.
    /// - The file format version is not supported.
    #[instrument(level = "debug")]
    pub fn open(path: impl AsRef<Path> + Debug) -> crate::RealmResult<Self> {
        let file = std::fs::File::open(path)?;
        let mmap = unsafe { Mmap::map(&file)? };
        let hdr = Header::parse(&mmap[..Header::SIZE])?;

        if hdr.is_encrypted() {
            return Err(RealmFileError::Unsupported {
                reason: "Encrypted Realm files are not supported".to_string(),
            });
        }

        match hdr.file_format_version() {
            (9, 9) | (24, 24) => {}
            version => {
                return Err(RealmFileError::Unsupported {
                    reason: format!(
                        "Unsupported Realm format version ({}.{}, supported: 9.9 and 24.24)",
                        version.0, version.1,
                    ),
                });
            }
        }

        Ok(Realm { mmap, hdr })
    }

    #[inline(always)]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.mmap
    }

    #[inline(always)]
    pub(crate) fn slice(&self, ref_: RealmRef, len: usize) -> &[u8] {
        let o = ref_.to_offset();
        if o + len > self.mmap.len() {
            panic!("offset 0x{o:X} outside file");
        }
        &self.mmap[o..o + len]
    }

    #[inline(always)]
    pub(crate) fn payload(&self, ref_: RealmRef, payload_len: usize) -> &[u8] {
        let payload_offset = ref_ + NodeHeader::SIZE;
        self.slice(payload_offset, payload_len)
    }

    #[inline(always)]
    pub(crate) fn header(&self, ref_: RealmRef) -> crate::RealmResult<NodeHeader> {
        let bytes = self.slice(ref_, NodeHeader::SIZE);
        NodeHeader::parse(bytes)
    }

    pub(crate) fn top_ref(&self) -> RealmRef {
        self.hdr.current_top_ref()
    }

    /// Whether this file uses one of the modern file formats (24), where
    /// tables store their rows in cluster trees.
    pub(crate) fn is_modern(&self) -> bool {
        self.hdr.file_format_version() == (24, 24)
    }

    /// Create a reference to the [`Group`] in this Realm database. The
    /// [`Group`] is the main entrypoint for interacting with the tables.
    pub fn into_group(self) -> crate::RealmResult<Group> {
        let ref_ = self.top_ref();
        let realm = Arc::new(self);
        let array = Array::from_ref(Arc::clone(&realm), ref_)?;

        Group::build(array, realm)
    }
}

#[derive(Clone)]
pub(crate) struct RealmNode {
    pub(crate) realm: Arc<Realm>,
    pub(crate) ref_: RealmRef,
    pub(crate) header: NodeHeader,
    cached_payload_len: usize,
}

impl Debug for RealmNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let payload = self.payload();

        f.debug_struct("RealmNode")
            .field("ref_", &self.ref_)
            .field("header", &self.header)
            .field(
                "payload",
                &format!(
                    "<{} byte{}>",
                    payload.len(),
                    if payload.len() == 1 { "" } else { "s" }
                ),
            )
            .finish()
    }
}

impl Node for RealmNode {
    fn from_ref(realm: Arc<Realm>, ref_: RealmRef) -> crate::RealmResult<Self> {
        let header = realm.header(ref_)?;
        let cached_payload_len = header.payload_len();

        Ok(Self {
            realm,
            ref_,
            header,
            cached_payload_len,
        })
    }
}

impl RealmNode {
    #[inline(always)]
    pub(crate) fn payload(&self) -> &[u8] {
        self.realm.payload(self.ref_, self.cached_payload_len)
    }
}

/// Zero-copy borrowed view of a Realm node backed directly by the mmap slice.
/// Avoids `Arc<Realm>` cloning and atomic reference-counting in hot loops.
#[derive(Clone, Copy)]
pub(crate) struct NodeView<'a> {
    pub(crate) mmap: &'a [u8],
    pub(crate) header: NodeHeader,
    pub(crate) payload: &'a [u8],
}

impl<'a> NodeView<'a> {
    #[inline(always)]
    pub(crate) fn from_ref(mmap: &'a [u8], ref_: RealmRef) -> crate::RealmResult<Self> {
        let offset = ref_.to_offset();
        let hdr_end = offset.checked_add(NodeHeader::SIZE).ok_or_else(|| {
            RealmFileError::InvalidRealmFile {
                reason: format!("node offset 0x{offset:X} overflow"),
            }
        })?;
        if hdr_end > mmap.len() {
            return Err(RealmFileError::InvalidRealmFile {
                reason: format!("node offset 0x{offset:X} outside file"),
            });
        }
        let header = NodeHeader::parse(&mmap[offset..hdr_end])?;
        let payload_len = header.payload_len();
        let payload_end = hdr_end.checked_add(payload_len).ok_or_else(|| {
            RealmFileError::InvalidRealmFile {
                reason: format!("node payload at 0x{offset:X} overflow"),
            }
        })?;
        if payload_end > mmap.len() {
            return Err(RealmFileError::InvalidRealmFile {
                reason: format!("node payload at 0x{offset:X} outside file"),
            });
        }
        Ok(Self {
            mmap,
            header,
            payload: &mmap[hdr_end..payload_end],
        })
    }

    #[inline(always)]
    pub(crate) fn size(&self) -> usize {
        self.header.size as usize
    }

    #[inline(always)]
    pub(crate) fn width(&self) -> u8 {
        self.header.width()
    }

    #[inline(always)]
    pub(crate) fn get(&self, index: usize) -> u64 {
        debug_assert!(index < self.size());
        crate::utils::read_array_value(self.payload, self.header.width(), index)
    }

    #[inline(always)]
    pub(crate) fn get_ref(&self, index: usize) -> Option<RealmRef> {
        let ref_ = self.get(index);
        if ref_ == 0 {
            return None;
        }
        Some(RealmRef::new(ref_ as usize))
    }

    #[inline(always)]
    pub(crate) fn get_ref_or_tagged_value(
        &self,
        index: usize,
    ) -> Option<crate::array::RefOrTaggedValue> {
        let value = self.get(index);
        if value == 0 {
            return None;
        }
        Some(crate::array::RefOrTaggedValue::from_raw(value))
    }

    #[inline(always)]
    pub(crate) fn get_node(&self, index: usize) -> crate::RealmResult<Option<NodeView<'a>>> {
        match self.get_ref(index) {
            Some(ref_) => NodeView::from_ref(self.mmap, ref_).map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::realm::NodeHeader;

    #[test]
    fn test_node_header() {
        // let bytes = 0x41414141_02000002_0A000000_00000000u128.to_be_bytes();
        let bytes = [0x41, 0x41, 0x41, 0x41, 0b10, 0x00, 0x00, 0x02];
        dbg!(&bytes);
        let header = NodeHeader::parse(&bytes).unwrap();

        dbg!(&header);
        eprintln!("flags: {:08b}", header.flags);

        assert!(!header.is_inner_bptree());
        assert!(!header.has_refs());
        assert!(!header.context_flag());
        assert!(header.width_scheme() == 0);
        eprintln!("element width: {}", header.width());
        assert_eq!(header.width(), 2);
        assert_eq!(header.size, 2);
        eprintln!("payload length: {}", header.payload_len());
        // 10 bits -> 2 bytes -> align to 8
        // assert!(header.payload_len() == 8);

        // let bytes = 0x41414141_4600000Au64.to_be_bytes();
        let bytes = [0x41, 0x41, 0x41, 0x41, 0b01000110, 0x00, 0x00, 0x0A];
        dbg!(&bytes);
        let header = NodeHeader::parse(&bytes).unwrap();

        dbg!(&header);
        eprintln!(
            "flags: {:08b} width_ndx: {} width_scheme: {}",
            header.flags,
            header.width(),
            header.width_scheme()
        );

        assert!(!header.is_inner_bptree());
        assert!(header.has_refs());
        assert!(!header.context_flag());
        assert_eq!(header.width_scheme(), 0);
        eprintln!("element width: {}", header.width());
        assert_eq!(header.width(), 32);
        assert_eq!(header.size, 10);
        eprintln!("payload length: {}", header.payload_len());
        // 32 bits -> 4 bytes -> *10 = 40 -> align to 8
        assert_eq!(header.payload_len(), 40);
    }
}
