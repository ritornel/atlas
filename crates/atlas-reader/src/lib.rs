#![forbid(unsafe_code)]

//! Hardened offline `file://` reader, exhaustive Stages 1–4 + 3b candidate
//! retrieval, identification waterfall, and plain-text entity renderer for
//! Static Metadata Atlas v1 snapshots.

pub mod archive;
#[cfg(feature = "cli")]
pub mod compare;
pub mod error;
pub mod fs_safe;
pub mod identify;
pub mod render;

pub use archive::{ArchiveStats, OfflineArchive, ShardVerifyStats};
#[cfg(feature = "cli")]
pub use compare::{NamespaceDiff, compare_archives, list_links};
pub use error::ReaderError;
pub use identify::{
    DiscIdInput, FolderQuery, IdentifyOptions, IdentifyOutcome, IdentifyStage, RetrievalResult,
    Stage1Candidate, Stage1Retrieval, Stage2Candidate, Stage2Retrieval, Stage3Candidate,
    Stage3Retrieval, Stage4AutoAttachPolicy, Stage4Candidate, Stage4Retrieval,
    decide_from_retrieval, identify_folder, retrieve_candidates,
    retrieve_candidates_with_hidden_rg,
};
pub use render::{render_album_card, render_person_card};
