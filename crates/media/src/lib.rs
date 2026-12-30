pub mod args;
pub mod autoupdate;
pub mod cookiefile;
pub mod dash;
pub mod error;
pub mod gallery;
pub mod hls;
pub mod jsruntime;
pub mod motw;
pub mod pipeline;
pub mod preview;
pub mod probe;
pub mod stream_downloader;
pub mod subtitles;
pub mod toolchain;

#[cfg(test)]
mod test_support;

pub use args::{is_youtube_cookie_reload_stderr, BuildFfmpegArgs, BuildYtDlpArgs};
pub use autoupdate::{is_metered_connection, BackgroundUpdateStatus};
pub use cookiefile::{
    validate_netscape_cookie_file, validate_netscape_cookie_text, ValidatedCookieFile,
    MAX_COOKIE_FILE_BYTES,
};
pub use dash::{
    dash_manifest_to_probe, download_dash_representation, is_dash_manifest_url,
    parse_dash_manifest, probe_dash_url, DashManifest, DashRepresentation, DashSegmentList,
    DashSegmentTemplate, MAX_DASH_MANIFEST_BYTES,
};
pub use error::{is_drm_stderr, MediaError, DRM_PROTECTED_MESSAGE};
pub use hls::{
    decode_hls_key_response, download_segments_resilient, fetch_hls_key, is_html_error_payload,
    parse_hls_master_playlist, parse_hls_media_playlist, validate_media_container_header,
    validate_media_output_file, validate_media_segment_bytes, HlsKey, HlsMasterPlaylist,
    HlsMediaPlaylist, HlsSegment, HlsVariant, ProgressBoundedRefresh, SegmentFaultBudget,
    SegmentedDownloadReport,
};
pub use pipeline::{
    format_media_filename, DownloadOptions, DownloadOutcome, DownloadProgress, FfmpegProgress,
    LocalMediaOptions, MediaMetadata, MediaPipeline, MediaProgressEvent, SubtitleInput,
};
pub use preview::{check_preview_ready, PreviewReadiness, DEFAULT_PREVIEW_MIN_BYTES};
pub use probe::{
    audio_preset_recommendations, classify_video_in_playlist_details,
    classify_video_in_playlist_url, parse_ytdlp_probe_json, pick_format_option, probe_url,
    probe_url_with_binary, quality_summary_tags, AudioPresetRecommendation, ProbeOptions,
    VideoInPlaylistClassification,
};
pub use subtitles::{
    deduplicate_srt, deduplicate_subtitle_file, deduplicate_subtitle_text, deduplicate_vtt,
    detect_image_extension, download_thumbnail_url, resolve_best_thumbnail_from_probe,
    resolve_best_thumbnail_url, select_subtitle_language, SubtitleFormat, SubtitlesOnlyOptions,
    SubtitlesOnlyOutcome, ThumbnailDownloadOptions, ThumbnailOutcome, MAX_THUMBNAIL_BYTES,
};
pub use toolchain::{
    discover_ytdlp_only, parse_ytdlp_calver, validate_custom_ytdlp_version, MediaToolchain,
    ResolvedBinary, ToolchainConfig, MIN_CUSTOM_YTDLP_VERSION,
};

pub fn media_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
