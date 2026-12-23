use crate::AtlasFormatError;
use crate::caps::MAX_SHARDS_PER_NAMESPACE;
use crate::manifest::{validate_blake3_hex, validate_generation_id};

/// License isolation layer of a compiled-in namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtlasLayer {
    /// Layer 1: meant for CC0 1.0 facts. `docs/schema.md`, section 6.1, has the exceptions that
    /// are still in it.
    Layer1Cc0,
    /// Layer 2: attribution-only / CC0 overlays (Muziekweb ODC-By 1.0, AcousticBrainz CC0).
    Layer2Overlay,
    /// Layer 3: CC BY-SA 4.0 opt-in pack (Wikimedia Enterprise Structured Contents).
    Layer3ShareAlike,
}

/// Compiled-in v1 namespace IDs.
///
/// Namespace paths are never read from `manifest.json`; every known `ns_id` maps
/// deterministically through this table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u16)]
pub enum NamespaceId {
    Albums = 1,
    AlbumExtra = 2,
    People = 3,
    IdDiscId = 4,
    IdCdStubs = 5,
    IdBarcode = 6,
    IdDurDs = 7,
    IdTitle = 8,
    Redirects = 9,
    GidRedirects = 10,
    Layer2Muziekweb = 16,
    Layer2AcousticBrainz = 17,
    Layer3Wiki = 32,
}

/// Static specification of a compiled-in Atlas v1 namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamespaceSpec {
    pub id: NamespaceId,
    pub path: &'static str,
    pub layer: AtlasLayer,
    pub default_n_shards: u32,
    pub default_depth: u8,
    pub uses_dict: bool,
    pub is_binary_dur: bool,
    pub optional_by_default: bool,
}

impl NamespaceId {
    /// All known v1 namespaces in ascending `ns_id` order.
    pub const ALL: &'static [NamespaceId] = &[
        Self::Albums,
        Self::AlbumExtra,
        Self::People,
        Self::IdDiscId,
        Self::IdCdStubs,
        Self::IdBarcode,
        Self::IdDurDs,
        Self::IdTitle,
        Self::Redirects,
        Self::GidRedirects,
        Self::Layer2Muziekweb,
        Self::Layer2AcousticBrainz,
        Self::Layer3Wiki,
    ];

    /// Look up a compiled-in namespace by its numeric `u16` ID.
    pub const fn from_u16(id: u16) -> Option<Self> {
        match id {
            1 => Some(Self::Albums),
            2 => Some(Self::AlbumExtra),
            3 => Some(Self::People),
            4 => Some(Self::IdDiscId),
            5 => Some(Self::IdCdStubs),
            6 => Some(Self::IdBarcode),
            7 => Some(Self::IdDurDs),
            8 => Some(Self::IdTitle),
            9 => Some(Self::Redirects),
            10 => Some(Self::GidRedirects),
            16 => Some(Self::Layer2Muziekweb),
            17 => Some(Self::Layer2AcousticBrainz),
            32 => Some(Self::Layer3Wiki),
            _ => None,
        }
    }

    /// Numeric `u16` wire identifier.
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Static compiled-in metadata for this namespace.
    pub const fn spec(self) -> &'static NamespaceSpec {
        match self {
            Self::Albums => &NamespaceSpec {
                id: Self::Albums,
                path: "albums",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 131_072,
                default_depth: 17,
                uses_dict: true,
                is_binary_dur: false,
                optional_by_default: false,
            },
            // Reserved/deprecated namespace ID (credits now live in `albums.mb_p` / `dc_p`).
            Self::AlbumExtra => &NamespaceSpec {
                id: Self::AlbumExtra,
                path: "album_extra",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 2_048,
                default_depth: 11,
                uses_dict: true,
                is_binary_dur: false,
                optional_by_default: true,
            },
            Self::People => &NamespaceSpec {
                id: Self::People,
                path: "people",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 131_072,
                default_depth: 17,
                uses_dict: true,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::IdDiscId => &NamespaceSpec {
                id: Self::IdDiscId,
                path: "id/discid",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 4_096,
                default_depth: 12,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::IdCdStubs => &NamespaceSpec {
                id: Self::IdCdStubs,
                path: "id/cdstubs",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 4_096,
                default_depth: 12,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::IdBarcode => &NamespaceSpec {
                id: Self::IdBarcode,
                path: "id/barcode",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 4_096,
                default_depth: 12,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::IdDurDs => &NamespaceSpec {
                id: Self::IdDurDs,
                path: "id/dur_ds",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 8_192,
                default_depth: 13,
                uses_dict: false,
                is_binary_dur: true,
                optional_by_default: false,
            },
            Self::IdTitle => &NamespaceSpec {
                id: Self::IdTitle,
                path: "id/title",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 16_384,
                default_depth: 14,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::Redirects => &NamespaceSpec {
                id: Self::Redirects,
                path: "redirects",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 16_384,
                default_depth: 14,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::GidRedirects => &NamespaceSpec {
                id: Self::GidRedirects,
                path: "gid_redirects",
                layer: AtlasLayer::Layer1Cc0,
                default_n_shards: 4_096,
                default_depth: 12,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: false,
            },
            Self::Layer2Muziekweb => &NamespaceSpec {
                id: Self::Layer2Muziekweb,
                path: "layer2/muziekweb",
                layer: AtlasLayer::Layer2Overlay,
                default_n_shards: 512,
                default_depth: 9,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: true,
            },
            Self::Layer2AcousticBrainz => &NamespaceSpec {
                id: Self::Layer2AcousticBrainz,
                path: "layer2/acousticbrainz",
                layer: AtlasLayer::Layer2Overlay,
                default_n_shards: 4_096,
                default_depth: 12,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: true,
            },
            Self::Layer3Wiki => &NamespaceSpec {
                id: Self::Layer3Wiki,
                path: "layer3/wiki",
                layer: AtlasLayer::Layer3ShareAlike,
                default_n_shards: 4_096,
                default_depth: 12,
                uses_dict: false,
                is_binary_dur: false,
                optional_by_default: true,
            },
        }
    }

    /// Compiled-in relative namespace path (e.g. `"albums"`, `"id/dur_ds"`).
    pub const fn path(self) -> &'static str {
        self.spec().path
    }
}

/// Compute the deterministic shard ID for `key` within a namespace of `n_shards`.
///
/// Uses the little-endian low 32 bits of `blake3(key)` masked by `n_shards - 1`.
pub fn shard_id(key: &[u8], n_shards: u32) -> Result<u32, AtlasFormatError> {
    if !n_shards.is_power_of_two() || n_shards == 0 || n_shards > MAX_SHARDS_PER_NAMESPACE {
        return Err(AtlasFormatError::InvalidShardParams(format!(
            "n_shards must be a power of two in 1..={MAX_SHARDS_PER_NAMESPACE}, got {n_shards}"
        )));
    }
    let hash = blake3::hash(key);
    let b = hash.as_bytes();
    let low = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    Ok(low & (n_shards - 1))
}

/// Format the canonical archive-root relative shard path:
/// `v1/{gen}/{ns_path}/{sid:05x}.bin`.
pub fn shard_rel_path(gen_id: &str, ns: NamespaceId, sid: u32) -> Result<String, AtlasFormatError> {
    validate_generation_id(gen_id)?;
    let sub = shard_gen_rel_path(ns, sid)?;
    Ok(format!("v1/{gen_id}/{sub}"))
}

/// Format the generation-relative shard path: `{ns_path}/{sid:05x}.bin`.
pub fn shard_gen_rel_path(ns: NamespaceId, sid: u32) -> Result<String, AtlasFormatError> {
    if sid >= MAX_SHARDS_PER_NAMESPACE {
        return Err(AtlasFormatError::InvalidShardParams(format!(
            "shard id {sid} exceeds 5-hex-digit maximum {}",
            MAX_SHARDS_PER_NAMESPACE - 1
        )));
    }
    Ok(format!("{}/{sid:05x}.bin", ns.path()))
}

/// Format the canonical archive-root relative blob path:
/// `v1/blobs/{blake3_hex}.zst`.
pub fn blob_rel_path(blake3_hex: &str) -> Result<String, AtlasFormatError> {
    validate_blake3_hex(blake3_hex)?;
    Ok(format!("v1/blobs/{blake3_hex}.zst"))
}

/// Format the direct-archive blob path: `blobs/{blake3_hex}.zst`.
pub fn blob_sub_path(blake3_hex: &str) -> Result<String, AtlasFormatError> {
    validate_blake3_hex(blake3_hex)?;
    Ok(format!("blobs/{blake3_hex}.zst"))
}
