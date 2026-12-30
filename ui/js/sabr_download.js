/*
 * SABR audio download via the vendored googlevideo `SabrStream` (ui/vendor/).
 *
 * Runs inside the headless QuickJS resolver host (`qjs_resolver.rs`), whose
 * `fetch` bridge is binary-safe (base64 request/response bodies). The SABR
 * loop itself — protobuf ABR requests, UMP framing, segment assembly — is
 * entirely this vendored JS library, exactly as in the Node probe that
 * proved the protocol. Rust only receives the assembled audio chunks
 * (base64, one string per stream chunk) and writes them to the downloader's
 * staging file, after which the normal validation/commit pipeline runs.
 *
 * `cfg` is the `sabr` object produced by `youtube.js` resolve():
 *   { server_abr_streaming_url, video_playback_ustreamer_config, client,
 *     visitor_data, po_token, client_info, formats: [...], audio_itag }
 */
import { SabrStream } from '../vendor/googlevideo/dist/src/exports/sabr-stream.js';

function bytesToBase64(bytes) {
    let out = '';
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
        for (let j = i; j < Math.min(i + CHUNK, bytes.length); j++) out += String.fromCharCode(bytes[j]);
    }
    return btoa(out);
}

/** Map one resolver format row to the shape `SabrStream` expects. */
export function toSabrFormat(f) {
    const lm = f.last_modified;
    return {
        itag: f.itag,
        lastModified: typeof lm === 'number' ? lm : (Number(lm) || 0),
        xtags: f.xtags || undefined,
        mimeType: f.mime_type || f.mimeType || '',
        bitrate: f.bitrate || 0,
        width: f.width || undefined,
        height: f.height || undefined,
        audioTrackId: f.audio_track_id || f.audioTrackId || undefined,
        approxDurationMs: f.approx_duration_ms || f.approxDurationMs || 0,
        contentLength: f.content_length || f.contentLength || 0,
        isDrc: !!(f.is_drc ?? f.isDrc),
    };
}

/**
 * Pick the audio format to download and a video format to discard
 * (`SabrStream.selectFormats` requires both; with audio-only enabled the
 * video format is sent as a full-range buffered range and never fetched).
 * Preference mirrors the probe: itag 140 (m4a) first, then the highest
 * bitrate non-DRC audio.
 */
export function pickSabrFormats(formats, preferredAudioItag) {
    const mapped = formats.map(toSabrFormat);
    const audios = mapped.filter((f) => String(f.mimeType).startsWith('audio/'));
    const videos = mapped.filter((f) => String(f.mimeType).startsWith('video/'));
    let audio = null;
    if (preferredAudioItag) {
        audio = audios.find((f) => f.itag === preferredAudioItag && !f.isDrc) || null;
    }
    if (!audio) audio = audios.find((f) => f.itag === 140 && !f.isDrc) || null;
    if (!audio && audios.length) {
        audio = [...audios].sort((a, b) => {
            const aDrc = a.isDrc ? 1 : 0;
            const bDrc = b.isDrc ? 1 : 0;
            return aDrc - bDrc || (b.bitrate || 0) - (a.bitrate || 0);
        })[0];
    }
    return { audio, video: videos[0] || null, mapped };
}

export async function downloadSabrAudio(cfg) {
    if (!cfg || !cfg.server_abr_streaming_url) {
        throw new Error('SABR download: missing server_abr_streaming_url');
    }
    if (!cfg.video_playback_ustreamer_config) {
        throw new Error('SABR download: missing video_playback_ustreamer_config');
    }
    const { audio, video, mapped } = pickSabrFormats(cfg.formats || [], cfg.audio_itag);
    if (!audio) throw new Error('SABR download: no audio format in SABR config');
    if (!video) throw new Error('SABR download: no video format to discard (SabrStream requires one)');

    const stream = new SabrStream({
        fetch: (url, init) => globalThis.fetch(url, init),
        serverAbrStreamingUrl: cfg.server_abr_streaming_url,
        videoPlaybackUstreamerConfig: cfg.video_playback_ustreamer_config,
        clientInfo: cfg.client_info || undefined,
        poToken: cfg.po_token || undefined,
        durationMs: audio.approxDurationMs || Infinity,
        formats: mapped,
    });
    stream.on('error', (e) => {
        console.error('[SabrDownload] stream error:', e?.message || e);
    });

    const result = await stream.start({
        videoFormat: video,
        audioFormat: audio,
        enabledTrackTypes: 1, // AUDIO_ONLY — fetch the audio, discard the video
        maxRetries: 0, // fail fast back to the Rust retry/resolve ladder
    });

    const reader = result.audioStream.getReader();
    const chunksBase64 = [];
    let bytes = 0;
    try {
        for (;;) {
            const { done, value } = await reader.read();
            if (done) break;
            if (value && value.length) {
                chunksBase64.push(bytesToBase64(value));
                bytes += value.length;
            }
        }
    } catch (e) {
        throw new Error(`SABR download failed mid-stream: ${e?.message || e}`);
    }
    if (!bytes) throw new Error('SABR download produced no audio bytes');
    return { chunks_base64: chunksBase64, bytes, audio_itag: audio.itag, client: cfg.client || null };
}

globalThis.__auralis_sabr_download = downloadSabrAudio;
