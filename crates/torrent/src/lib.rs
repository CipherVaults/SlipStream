pub mod bencode;
pub mod bitmap;
pub mod blocklist;
pub mod creator;
pub mod error;
pub mod exclude;
pub mod magnet;
pub mod manager;
pub mod metadata;
pub mod ownership;
pub mod peers;
pub mod speed;
pub mod storage;
pub mod trackers;
pub mod watch;
pub mod webseed;

pub use bitmap::PieceBitmap;
pub use bytes::Bytes;
pub use creator::create_v1_torrent;
pub use error::TorrentError;
pub use exclude::{ExcludedFilePatterns, FileExclusionEvaluation, RECOMMENDED_EXCLUDED_PATTERNS};
pub use magnet::{
    extract_labeled_info_hash, extract_labeled_magnet_uri, is_magnet_or_info_hash_source,
    normalize_torrent_source, parse_magnet_uri, parse_raw_info_hash, ParsedMagnet,
};
pub use manager::{
    seeding_limit_reached, should_stop_seeding_for_seed_cap, FilePriority, ProtocolEncryptionMode,
    SeedingLimitConfig, SeedingStopReason, TorrentAddOptions, TorrentFileSnapshot, TorrentManager,
    TorrentManagerConfig, TorrentStatsReport,
};
pub use metadata::{
    build_v1_multi_file_torrent, build_v1_single_file_torrent, parse_torrent_bytes,
    TorrentFileSpec, TorrentMetadata, TorrentVersion, MAX_TORRENT_BYTES,
};
pub use ownership::TorrentOwnershipStore;
pub use peers::{parse_peer_addr, peer_ip_allowed, validate_peer_ip};
pub use speed::{SpeedSmoother, DEFAULT_SPEED_WINDOW};
pub use storage::{ConfinedStorageFactory, ConfinedTorrentStorage};
pub use tokio_util::sync::CancellationToken;
pub use watch::{
    wait_for_torrent_file_ready, ReadyTorrentFile, WatchFileDeleter, WatchFolderAddedEvent,
    WatchFolderConfig, WatchFolderEvent, WatchFolderService, WatchFolderServiceOptions,
    WatchPostAddAction,
};
pub use webseed::{build_web_seed_url, WebSeedClient};

pub fn torrent_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
