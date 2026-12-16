pub mod args;
pub mod autoupdate;
pub mod cookiefile;
pub mod dash;
pub mod error;
pub mod gallery;
pub mod jsruntime;
pub mod motw;
pub mod pipeline;
pub mod preview;
pub mod probe;
pub mod stream_downloader;
pub mod toolchain;

#[cfg(test)]
mod test_support;

pub use args::{BuildFfmpegArgs, BuildYtDlpArgs};
pub use autoupdate::{is_metered_connection, BackgroundUpdateStatus};
pub use cookiefile::{
    validate_netscape_cookie_file, validate_netscape_cookie_text, ValidatedCookieFile,
    MAX_COOKIE_FILE_BYTES,
};
pub use dash::{
    dash_manifest_to_probe, is_dash_manifest_url, parse_dash_manifest, probe_dash_url,
    DashManifest, DashRepresentation, DashSegmentList, DashSegmentTemplate,
    MAX_DASH_MANIFEST_BYTES,
};
pub use error::MediaError;
pub use pipeline::{
    format_media_filename, DownloadOptions, DownloadOutcome, DownloadProgress, FfmpegProgress,
    LocalMediaOptions, MediaMetadata, MediaPipeline, MediaProgressEvent, SubtitleInput,
};
pub use preview::{check_preview_ready, PreviewReadiness, DEFAULT_PREVIEW_MIN_BYTES};
pub use probe::{
    audio_preset_recommendations, parse_ytdlp_probe_json, pick_format_option, probe_url,
    probe_url_with_binary, quality_summary_tags, AudioPresetRecommendation, ProbeOptions,
};
pub use toolchain::{discover_ytdlp_only, MediaToolchain, ResolvedBinary, ToolchainConfig};

pub fn media_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
