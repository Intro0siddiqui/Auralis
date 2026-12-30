/*
 * youtube.js resolver
 * -------------------
 * Thin wrapper around the vendored `youtubei.js` library (ui/vendor/, loaded
 * on demand as an ES module — no CDN dependency). It turns a user-facing URL
 * (YouTube video/playlist, or a direct audio file link) into a resolved object
 * the Rust `download_audio` command can stream directly:
 *
 *   { kind: 'track', stream_url, title, ext, total_bytes, thumbnail, platform }
 *   { kind: 'playlist', items: [ { url, title }, ... ] }
 *
 * Resolution (InnerTube/signature handling) stays in JS; the Rust side only
 * fetches bytes, so no yt-dlp / ffmpeg sidecars are required.
 */

/**
 * Native HTTP fetch bridge that delegates requests to Rust's reqwest client
 * when running inside Tauri, completely bypassing Android WebView CORS restrictions.
 */
/**
 * Encode binary bodies as base64 for the Rust bridge (which decodes with the
 * `base64` crate). Chunked to avoid call-stack limits on large buffers.
 */
function btoaBytes(bytes) {
    let binary = '';
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
        const end = Math.min(i + CHUNK, bytes.length);
        for (let j = i; j < end; j++) binary += String.fromCharCode(bytes[j]);
    }
    return btoa(binary);
}

function bytesToText(bytes) {
    return new TextDecoder().decode(bytes);
}

async function nativeFetch(input, init = {}) {
    let url = typeof input === 'string' ? input : (input?.url || String(input));
    let method = init?.method || input?.method || 'GET';
    const cleanHeaders = {};

    const extractHeaders = (hdrs) => {
        if (!hdrs) return;
        if (Array.isArray(hdrs)) {
            for (const [k, v] of hdrs) {
                if (v !== undefined && v !== null) cleanHeaders[String(k)] = String(v);
            }
        } else if (typeof hdrs.forEach === 'function') {
            hdrs.forEach((v, k) => {
                if (v !== undefined && v !== null) cleanHeaders[String(k)] = String(v);
            });
        } else if (typeof hdrs === 'object') {
            for (const [k, v] of Object.entries(hdrs)) {
                if (v !== undefined && v !== null) cleanHeaders[String(k)] = String(v);
            }
        }
    };

    if (input?.headers) extractHeaders(input.headers);
    if (init?.headers) extractHeaders(init.headers);

    let body = null;
    let bodyBase64 = null;
    if (init?.body !== undefined && init?.body !== null) {
        const rawBody = init.body;
        if (typeof rawBody === 'string') {
            body = rawBody;
        } else if (rawBody instanceof Uint8Array) {
            bodyBase64 = btoaBytes(rawBody);
        } else if (rawBody instanceof ArrayBuffer) {
            bodyBase64 = btoaBytes(new Uint8Array(rawBody));
        } else if (ArrayBuffer.isView(rawBody)) {
            bodyBase64 = btoaBytes(new Uint8Array(rawBody.buffer, rawBody.byteOffset, rawBody.byteLength));
        } else if (typeof rawBody === 'object' && typeof rawBody.text === 'function') {
            try { body = await rawBody.text(); } catch (_) { body = String(rawBody); }
        } else if (typeof rawBody === 'object') {
            try { body = JSON.stringify(rawBody); } catch (_) { body = String(rawBody); }
        } else {
            body = String(rawBody);
        }
    } else if (input && typeof input.clone === 'function') {
        try {
            body = await input.clone().text();
        } catch (_) {}
    } else if (input?.body) {
        const rawBody = input.body;
        if (typeof rawBody === 'string') {
            body = rawBody;
        } else if (rawBody instanceof Uint8Array || rawBody instanceof ArrayBuffer) {
            bodyBase64 = btoaBytes(new Uint8Array(rawBody instanceof ArrayBuffer ? rawBody : rawBody));
        }
    }

    try {
        const invoke =
            window.__TAURI__?.core?.invoke ||
            window.__TAURI__?.invoke ||
            window.__TAURI_INTERNALS__?.invoke ||
            window.Auralis?.bridge?.invoke;

        if (typeof invoke === 'function') {
            const request = { url, method, headers: cleanHeaders };
            if (bodyBase64) request.body_base64 = bodyBase64;
            else if (body) request.body = body;
            const resp = await invoke('http_fetch', { request });

            let bytes = null;
            if (resp && typeof resp.body_base64 === 'string' && resp.body_base64) {
                const bin = atob(resp.body_base64);
                bytes = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i) & 0xff;
            } else if (typeof resp?.body === 'string') {
                bytes = new TextEncoder().encode(resp.body);
            }

            return new Response(bytes, {
                status: resp.status,
                statusText: resp.status_text,
                headers: new Headers(resp.headers),
            });
        }
    } catch (err) {
        console.warn('[YouTubeResolver] Native http_fetch failed:', err?.message || err);
    }

    return window.fetch(input, init);
}

/**
 * Format preference scoring.
 *
 * The itag-140 preference is about rodio: `rodio 0.22.2` has no opus feature,
 * and the fallback decoder chain cannot decode webm/opus without one.
 *
 * It is NOT a statement about this project's ability to play opus. Opus is
 * decoded by our own `OpusSource` (`src/infrastructure/media/opus.rs` —
 * `rusty-opus` with AVX2/NEON SIMD on 64-bit, `opus_decoder` on 32-bit), and
 * `player.rs` routes WebM/Opus streams straight to it as `DecodedAudioSource::Opus`
 * without rodio at all. So an earlier version of this comment took rodio's
 * missing opus feature and concluded from it that webm/opus must never be
 * preferred. The premise was true and the conclusion did not follow, which is
 * the same shape as the self-contradictory comment in po_token.js:263: nobody
 * rechecked it after OpusSource landed underneath.
 *
 * The concrete cost: with the default `mp4` target, `scoreFn` adds +0.5 to
 * anything mp4-ish, so muxed itag 18 scores 1.5 while opus itag 251 scores 1.0
 * and the audio-only tie-breaker never runs. We take a 360p video remux over a
 * high-quality audio-only stream — the exact waste `pickLegacyProgressive`
 * documents itself as avoiding.
 *
 * NOT fixed here, deliberately. Whether the CDN will serve an opus url is a
 * question about the edge, not about our decoder, and on the one network we have
 * data for the only url that has ever downloaded was the muxed itag 18.
 * Promoting opus on the strength of "we can decode it" would be a decoder's
 * opinion standing in for a measurement. So opus is now *counted and reported*
 * (`opusWithUrl`) and the ordering is left alone until a device report says
 * whether those urls are servable.
 */
function scoreFormat(fmt) {
    const mime = (fmt.mimeType || fmt.mime_type || '').toLowerCase();
    // itag 140 = standard M4A 128kbps, usually FastStart from YouTube CDN
    if (fmt.itag === 140) return 3;
    if (mime.includes('mp4') && !mime.includes('video')) return 2;
    if (mime.includes('m4a')) return 2;
    return 1;
}


/**
 * Numeric client names as they appear on the SABR wire (video_streaming
 * ClientInfo.client_name). From the vendored youtubei 4.0.3 client-name enum.
 */
const NUMERIC_CLIENT_NAMES = {
    IOS: 5, WEB: 1, MWEB: 2, WEB_KIDS: 76, WEB_REMIX: 67, ANDROID: 3,
    ANDROID_CREATOR: 14, ANDROID_MUSIC: 21, ANDROID_VR: 28, VISIONOS: 101,
    TVHTML5: 7, TVHTML5_SIMPLY: 74, TVHTML5_SIMPLY_EMBEDDED_PLAYER: 85,
    WEB_EMBEDDED_PLAYER: 56, WEB_CREATOR: 62,
};

/**
 * One format row → the plain-JSON shape the vendored googlevideo
 * `SabrStream` expects (mapped by `toSabrFormat` in sabr_download.js).
 * Works on both the actions.execute path's plain rows and the getInfo
 * path's FormatStream instances (snake_case fields).
 */
function buildSabrFormatRow(f) {
    if (!f) return null;
    const lm = f.last_modified_ms ?? f.lastModified ?? f.last_modified;
    const lastModified = lm instanceof Date ? lm.getTime() : (Number(lm) || 0);
    const audioTrackId = f.audioTrackId ?? f.audio_track?.id ?? f.audioTrack?.id ?? undefined;
    return {
        itag: f.itag,
        lastModified: Number.isFinite(lastModified) ? lastModified : 0,
        xtags: f.xtags || undefined,
        mime_type: f.mime_type || f.mimeType || '',
        bitrate: f.bitrate || 0,
        width: f.width,
        height: f.height,
        audio_track_id: audioTrackId,
        approx_duration_ms: Number(f.approx_duration_ms ?? f.approxDurationMs) || 0,
        content_length: Number(f.content_length ?? f.contentLength) || 0,
        is_drc: !!(f.is_drc ?? f.isDrc),
    };
}

/**
 * ClientInfo for the SABR ABR request. Derived from the session's own context
 * where it is available; the wire number comes from the winning client.
 * Falls back to the probe-verified ANDROID-ish shape otherwise.
 */
function buildClientInfo(client, opts, winningClient) {
    const ctx = client?.session?.context?.client || {};
    const name = String(winningClient || ctx.clientName || 'ANDROID').toUpperCase();
    const clientName = NUMERIC_CLIENT_NAMES[name] ?? 3;
    const screenW = ctx.screenWidthPoints ?? ctx.windowWidthPoints ?? 0;
    const screenH = ctx.screenHeightPoints ?? ctx.windowHeightPoints ?? 0;
    return {
        deviceMake: ctx.deviceMake || '',
        deviceModel: ctx.deviceModel || '',
        clientName,
        clientVersion: ctx.clientVersion || String(ctx.clientName || ''),
        osName: ctx.osName || '',
        osVersion: ctx.osVersion || '',
        acceptLanguage: ctx.hl || opts?.hl || 'en',
        acceptRegion: ctx.gl || opts?.gl || 'US',
        screenWidthPoints: screenW,
        screenHeightPoints: screenH,
        screenPixelDensity: ctx.screenPixelDensity || 0,
        clientFormFactor: 2,
        windowWidthPoints: screenW,
        windowHeightPoints: screenH,
        screenDensityFloat: ctx.screenDensityFloat || 0,
        utcOffsetMinutes: String(ctx.utcOffsetMinutes ?? '0'),
        timeZone: ctx.timeZone || 'UTC',
        chipset: ctx.chipset || '',
        androidSdkVersion: ctx.androidSdkVersion || 36,
        gmscoreVersionCode: ctx.gmscoreVersionCode || 0,
    };
}

/**
 * Build the opaque SABR config the Rust downloader passes to
 * `sabr_download.js` via the QuickJS entry's `sabr` action.
 *
 * Returns null when the payload carries no SABR metadata (the direct-URL
 * path is the intended one for those tracks).
 */
function buildSabrConfig(info, client, winningClient, opts, tokenIsWebBound) {
    const sd = info?.streaming_data || {};
    const serverAbr = sd.server_abr_streaming_url || info?.server_abr_streaming_url || null;
    const uws = info?.player_config?.media_common_config?.media_ustreamer_request_config?.video_playback_ustreamer_config || null;
    if (!serverAbr || !uws) return null;
    const formats = [...(sd.adaptive_formats || []), ...(sd.formats || [])]
        .filter((f) => f)
        .map(buildSabrFormatRow)
        .filter((f) => f && f.itag !== undefined && f.itag !== null);
    const audioFmts = formats.filter((f) => String(f.mime_type).startsWith('audio/'));
    if (!audioFmts.length) return null;
    // Only a caller-supplied token passes through — minted (web-family) tokens
    // are invalid on the SABR request for non-web clients, same rule as the
    // pot_scope CDN path.
    const userToken = !tokenIsWebBound ? (opts?.poToken || opts?.po_token || null) : null;
    return {
        server_abr_streaming_url: serverAbr,
        video_playback_ustreamer_config: uws,
        client: winningClient || null,
        client_info: buildClientInfo(client, opts, winningClient),
        formats,
        audio_itag: (audioFmts.find((f) => f.itag === 140 && !f.is_drc) || audioFmts[0])?.itag ?? null,
        po_token: userToken,
        visitor_data: opts?.visitorData || opts?.visitor_data || null,
    };
}

/**
 * Compact one-line-per-client summary of how each InnerTube client reacted.
 *
 * Release builds emit nothing to logcat, so this string is the only
 * device-visible evidence of what each client returned — it is embedded in
 * resolve failure messages, rendered in the download row and copied by the
 * "Copy report" action.
 *
 * Example: `MWEB ok/audio-url a3/3 aurl 2 sabr0 431ms* | ANDROID 403 55ms | TV sabr-only a6/0 aurl 0 sabr1`
 * (`*` marks the client whose formats were actually used)
 */
function formatClientReport(report) {
    if (!Array.isArray(report) || !report.length) return 'no client attempts recorded';
    return report
        .map((e) => {
            const mark = e.chosen ? '*' : ' ';
            const head = e.chosen ? 'ok' : e.status || e.reason || 'fail';
            const nums = `a${e.adaptive ?? 0}/p${e.progressive ?? 0} aurl${e.adaptiveWithUrl ?? 0} audio${e.audioWithUrl ?? 0}${e.sabrStreamingUrl ? ' sabr1' : ''}`;
            const extra = [];
            if (e.legacyProgressive) extra.push('legacy');
            if (e.ms) extra.push(`${e.ms}ms`);
            if (e.error) extra.push(String(e.error).slice(0, 60));
            return `${mark}${e.client} ${head} ${nums}${extra.length ? ' ' + extra.join(' ') : ''}`;
        })
        .join(' | ');
}

class YouTubeResolver {
    constructor() {
        this._modulePromise = null;
        this._clients = {};
    }

    /** Exposed so the downloads UI can render/copy the same report. */
    static formatClientReport(report) {
        return formatClientReport(report);
    }

    async _loadModule() {
        if (!this._modulePromise) {
            this._modulePromise = import('../vendor/youtubei.esm.mjs').catch(() => import('./vendor/youtubei.esm.mjs'));
        }
        return this._modulePromise;
    }

    async _client(opts = {}) {
        const mod = await this._loadModule();
        const { Platform } = mod;
        const Ctor = mod.default || mod.Innertube || mod.YouTube;
        if (!Ctor) throw new Error('youtube.js failed to expose Innertube/YouTube');

        // Ensure Platform evaluation & native network fetching are configured
        if (Platform && typeof Platform.load === 'function' && Platform.shim) {
            Platform.load({
                ...Platform.shim,
                fetch: nativeFetch,
                eval: async (data, env) => {
                    try {
                        const fn = new Function(...Object.keys(env || {}), data.output);
                        return fn(...Object.values(env || {}));
                    } catch (e) {
                        const msg = e?.message || String(e);
                        if (msg.includes('unsafe-eval') || msg.includes('CSP') || msg.includes('Refused to evaluate')) {
                            throw new Error(`YouTube signature decipher blocked by CSP: 'unsafe-eval' is required for youtube.js decipher (new Function). Current script-src lacks 'unsafe-eval' — add it to tauri.conf.json security.csp or fall back to TV/ANDROID_VR clients which need no decipher. Original: ${msg}`);
                        }
                        if (msg.includes('Function')) {
                            throw new Error(`YouTube decipher eval failed — signature may have changed or CSP blocked unsafe-eval. Try TV/ANDROID_VR fallback or update youtubei.js. Original: ${msg}`);
                        }
                        throw e;
                    }
                }
            });
        }

        let session = null;
        try {
            const sessMod = await import('./modules/session.js').catch(() => null);
            if (sessMod && typeof sessMod.getOrInitSession === 'function') {
                session = await sessMod.getOrInitSession(nativeFetch);
            }
        } catch (_) {}

        const cookieToUse = opts.cookie || session?.cookie || '';
        const vdToUse = opts.visitorData || opts.visitor_data || session?.visitorData || '';

        const key = [cookieToUse, opts.poToken || opts.po_token || '', vdToUse].join('|');
        if (!this._clients[key]) {
            const cfg = {
                retrieve_player: false,
            };
            if (cookieToUse) cfg.cookie = cookieToUse;
            // Wire poToken + visitorData for PO (youtubei expects po_token / visitor_data, also accepts camelCase)
            if (opts.poToken || opts.po_token) {
                const tok = opts.poToken || opts.po_token;
                cfg.poToken = tok;
                cfg.po_token = tok;
            }
            if (vdToUse) {
                cfg.visitorData = vdToUse;
                cfg.visitor_data = vdToUse;
            }

            try {
                if (typeof Ctor.create === 'function') {
                    this._clients[key] = await Ctor.create(cfg);
                } else {
                    this._clients[key] = new Ctor(cfg);
                }
            } catch (err) {
                console.warn('Failed to initialize Innertube with options, falling back to default create:', err);
                if (typeof Ctor.create === 'function') {
                    this._clients[key] = await Ctor.create();
                } else {
                    this._clients[key] = new Ctor();
                }
            }

            // Sync updated visitorData back to persistent session if derived by InnerTube
            const createdClient = this._clients[key];
            const activeVd = createdClient?.session?.context?.client?.visitorData;
            if (activeVd && (!session?.visitorData || activeVd !== session.visitorData)) {
                try {
                    const sessMod = await import('./modules/session.js').catch(() => null);
                    sessMod?.updateSessionVisitorData(activeVd);
                } catch (_) {}
            }
        }
        return this._clients[key];
    }

    isDirectAudio(url) {
        return /\.(mp3|m4a|aac|ogg|oga|opus|wav|flac|webm)(\?.*)?$/i.test(url);
    }

    extFromMime(mime) {
        if (!mime) return 'm4a';
        const m = String(mime).toLowerCase();
        if (m.includes('webm') || m.includes('opus')) return 'webm';
        if (m.includes('ogg')) return 'ogg';
        if (m.includes('wav')) return 'wav';
        if (m.includes('flac')) return 'flac';
        if (m.includes('mp4') || m.includes('m4a') || m.includes('aac')) {
            // video/mp4 progressive (itag 18 muxed) must stay mp4, not m4a
            if (m.startsWith('video/')) return 'mp4';
            return 'm4a';
        }
        if (m.includes('mpeg') || m.includes('mp3')) return 'mp3';
        return 'm4a';
    }

    extFromUrl(url) {
        const m = url.split('?')[0].match(/\.([a-z0-9]+)$/i);
        return m ? m[1].toLowerCase() : 'mp3';
    }

    pickThumb(thumb) {
        if (!thumb) return null;
        if (typeof thumb === 'string') return thumb;
        try {
            if (Array.isArray(thumb) && thumb.length) {
                return thumb[thumb.length - 1]?.url || thumb[0]?.url || null;
            }
            if (Array.isArray(thumb.contents) && thumb.contents.length) {
                return thumb.contents[thumb.contents.length - 1]?.url || thumb.contents[0]?.url || null;
            }
            if (thumb.url) return thumb.url;
        } catch (_) {}
        return null;
    }

    basename(url) {
        try {
            const u = new URL(url);
            const last = u.pathname.split('/').filter(Boolean).pop() || 'audio_track';
            return decodeURIComponent(last);
        } catch (_) {
            return 'audio_track';
        }
    }

    isPlaylistUrl(url) {
        return /[?&]list=([^&]+)/.test(url) && !/watch\?/.test(url);
    }

    extractVideoId(rawUrl) {
        const url = (rawUrl || '').trim();
        const idMatch = url.match(/(?:v=|youtu\.be\/|shorts\/|embed\/|^)([a-zA-Z0-9_-]{11})/);
        return idMatch ? idMatch[1] : url;
    }

    async resolve(rawUrl, opts = {}) {
        const url = (rawUrl || '').trim();
        if (!url) throw new Error('Empty URL');

        if (this.isDirectAudio(url)) {
            return {
                kind: 'track',
                stream_url: url,
                title: this.basename(url),
                ext: this.extFromUrl(url),
                total_bytes: null,
                thumbnail: null,
                platform: 'direct',
            };
        }

        if (this.isPlaylistUrl(url)) {
            const items = await this.resolvePlaylist(url, opts);
            return { kind: 'playlist', items };
        }

        const videoId = this.extractVideoId(url);

        // 2026 PO-token gate: mint po_token for ALL clients (TV/MWEB/WEB included — pot attached unconditionally)
        // Wrapped in dynamic import so resolver never becomes "unavailable" if bgutils missing.
        // Mint happens regardless of winningClient (before actions.execute) and even when caller passed TV preference
        // without token (opts.poToken empty) — visitorData-bound cache via generatePoTokenForVideo (nativeFetchPo for jnn-pa + interpreter_url).
        let client = null;
        // True when the token in play is one WE minted (or read from our own
        // cache). Those come from WebPoMinter, i.e. a BotGuard/WEB token, and a PO
        // token is platform-bound: only web-family clients honour it. A token the
        // user typed into Settings is left alone — that one may legitimately be an
        // iOS/Android token, so we must not assume anything about it.
        let tokenIsWebBound = false;

        // ── PO-token mint diagnostics ──────────────────────────────────────
        //
        // One report spans the whole resolve: the cache lookup, the mint, and
        // the `applyPoTokenToUrl` decision at the end. It has to, because the
        // question the owner needs answered ("can this WebView mint?") is not
        // answerable from any one of the three, and because the two states that
        // look identical from the outside — "no token" because minting failed,
        // and "no token" because a good Web token was correctly withheld from a
        // non-web client — only separate when the mint result and the placement
        // decision are read together.
        //
        // Imported from its own dependency-free module rather than from
        // `po_token.js`: if the mint module is what fails to load, the report
        // saying so has to come from somewhere that cannot also fail.
        const mintDiag = await import('./modules/po_diagnostics.js')
            .catch(() => import('./po_diagnostics.js'))
            .catch(() => null);
        const mintReport = mintDiag ? mintDiag.createMintReport({ videoId }) : null;
        // Attach the mint facts to a value on its way out, success or failure,
        // so `downloads.js` can archive them either way. This is the same
        // channel `client_report` already travels on, deliberately: one report
        // to copy, not two.
        const mintExtras = () => {
            if (!mintReport || !mintDiag) return {};
            return {
                mint_report: mintReport,
                mint_report_text: mintDiag.formatMintReport(mintReport),
                mint_state: mintDiag.classifyMintOutcome(mintReport),
            };
        };
        const throwWithDiag = (err) => {
            try { Object.assign(err, mintExtras()); } catch (_) {}
            return err;
        };

        if (opts.poToken || opts.po_token) {
            // The caller brought the token (Settings). We mint nothing and we
            // strip nothing, so the report must not claim either.
            if (mintReport) {
                mintReport.mint.tokenSource = 'user';
                mintDiag.recordNotAttempted(mintReport, 'a token was supplied by the caller (Settings) — nothing to mint');
            }
        }
        if (!opts.poToken && !opts.po_token) {
            try {
                const poMod = await import('./modules/po_token.js').catch(() => import('./po_token.js')).catch(() => null);
                if (poMod) {
                    const { getCachedPoToken, setCachedPoToken, generatePoTokenForVideo } = poMod;
                    // visitorData-bound cache: use session visitorData if available
                    let vdForCache = opts.visitorData || opts.visitor_data || null;
                    try {
                        const tmpForVd = await this._client(opts);
                        vdForCache = tmpForVd?.session?.context?.client?.visitorData || vdForCache;
                    } catch (_) {}
                    const cached = getCachedPoToken ? getCachedPoToken(videoId, vdForCache, mintReport) : null;
                    if (cached) {
                        opts = { ...opts, poToken: cached.poToken, po_token: cached.poToken, visitorData: cached.visitorData || vdForCache || opts.visitorData, visitor_data: cached.visitorData || vdForCache };
                        tokenIsWebBound = true;
                        console.log(`[YouTubeResolver] Using cached PO token for ${videoId}`);
                    } else if (generatePoTokenForVideo) {
                        const tmpClient = await this._client(opts);
                        const minted = await generatePoTokenForVideo(tmpClient, videoId, mintReport).catch((e) => {
                            console.warn('[YouTubeResolver] generatePoTokenForVideo threw:', e?.message || e);
                            return null;
                        });
                        if (minted?.poToken) {
                            opts = { ...opts, poToken: minted.poToken, po_token: minted.poToken, visitorData: minted.visitorData || vdForCache || opts.visitorData, visitor_data: minted.visitorData || vdForCache };
                            if (setCachedPoToken) setCachedPoToken(videoId, minted, mintReport);
                            tokenIsWebBound = true;
                            console.log(`[YouTubeResolver] Minted PO token for ${videoId}`);
                        } else {
                            console.warn(`[YouTubeResolver] No PO token minted for ${videoId} — will try TV/ANDROID_VR fallback`);
                        }
                    } else if (mintReport) {
                        mintDiag.recordNotAttempted(mintReport, 'po_token.js loaded but exported no generatePoTokenForVideo');
                    }
                } else if (mintReport) {
                    // The whole mint module is unreachable. Recorded, because
                    // "the module would not load" and "minting failed" lead to
                    // completely different fixes and used to look the same.
                    mintDiag.recordNotAttempted(mintReport, 'modules/po_token.js could not be imported (and neither could ../po_token.js)');
                }
            } catch (e) {
                console.warn('[YouTubeResolver] PO token import/mint skipped:', e?.message || e);
                if (mintReport) mintDiag.recordNotAttempted(mintReport, `mint threw: ${e?.message || e}`);
            }
        }
        try {
            client = await this._client(opts);
        } catch (e) {
            console.warn('[YouTubeResolver] _client init failed, falling back to TV client:', e?.message || e);
            // Ensure window.AuralisYouTube never becomes unavailable
            try { client = await this._client({}); } catch (_) { throw e; }
        }

        let info = null;
        let winningClient = null;
        let lastErr = null;
        // Per-client reaction log. Every attempted InnerTube client records what
        // it answered with (playability status, format counts, whether adaptive
        // formats carried real urls, whether a SABR `serverAbrStreamingUrl` was
        // present, and how long it took). Release builds write nothing to
        // logcat, so this is the only way to see how SABR/403 gating behaves
        // per client on the user's own network — it is surfaced in the download
        // row and copied by the "Copy report" action.
        const clientReport = [];

        const isAudioFormat = (f) => {
            if (!f) return false;
            if (f.has_audio && !f.has_video) return true;
            if (typeof f.mime_type === 'string' && f.mime_type.startsWith('audio/')) return true;
            if (f.has_audio) return true;
            return false;
        };

        const isDecipherable = (f) => Boolean(f && (f.url || f.signature_cipher || f.cipher || typeof f.decipher === 'function'));
        const isAudioOnlyProgressive = (f) => Boolean(f && f.has_audio && !f.has_video);

        const hasValidAudioContainer = (f) => {
            if (!f || !f.mime_type) return false;
            const mime = String(f.mime_type).toLowerCase();
            return (
                mime.startsWith('audio/mp4') ||
                mime.startsWith('audio/webm') ||
                mime.startsWith('audio/m4a') ||
                mime.startsWith('audio/ogg') ||
                mime.startsWith('audio/opus') ||
                mime.startsWith('video/mp4') ||
                mime.startsWith('video/webm')
            );
        };

        const hasValidAudioCodec = (f) => {
            if (!f) return false;
            const mime = String(f.mime_type || '').toLowerCase();
            return (
                mime.includes('opus') ||
                mime.includes('mp4a') ||
                mime.includes('aac') ||
                mime.includes('vorbis') ||
                mime.includes('flac') ||
                mime.startsWith('audio/mp4') ||
                mime.startsWith('audio/webm') ||
                mime.startsWith('audio/ogg')
            );
        };

        const selectBestAudioFormat = (candidates, quality = 'best', targetContainer = null) => {
            if (!candidates || !candidates.length) return null;
            const valid = candidates.filter((f) => f && isDecipherable(f));
            if (!valid.length) return candidates[0] || null;

            // Use global scoreFormat (itag 140 > mp4/m4a > other) — rodio 0.22.2 lacks opus, so never prefer webm/opus by default
            const scoreFn = (f) => {
                let base = scoreFormat(f);
                const mimeL = String(f.mime_type || f.mimeType || '').toLowerCase();
                const isVideo = Boolean(f.has_video || mimeL.includes('video'));
                if (targetContainer === 'mp4' && !isVideo && (mimeL.includes('mp4') || mimeL.includes('m4a'))) {
                    base += 0.5;
                } else if (targetContainer === 'webm' && !isVideo && (mimeL.includes('webm') || mimeL.includes('opus'))) {
                    base += 0.5;
                }
                return base;
            };

            const sorted = [...valid].sort((a, b) => {
                // Audio-only formats (itag 140 / 251) strictly outrank muxed video+audio formats (itag 18)
                const aAudioOnly = (isAudioOnlyProgressive(a) || !a.has_video) ? 1 : 0;
                const bAudioOnly = (isAudioOnlyProgressive(b) || !b.has_video) ? 1 : 0;
                if (bAudioOnly !== aAudioOnly) return bAudioOnly - aAudioOnly;

                const diffScore = scoreFn(b) - scoreFn(a);
                if (diffScore !== 0) return diffScore;
                // Secondary tie-breakers: direct URL, content-length, bitrate
                const aHasUrl = a.url ? 1 : 0;
                const bHasUrl = b.url ? 1 : 0;
                if (bHasUrl !== aHasUrl) return bHasUrl - aHasUrl;
                const aHasLen = ((a.content_length && a.content_length > 0) || (a.contentLength && parseInt(a.contentLength, 10) > 0)) ? 1 : 0;
                const bHasLen = ((b.content_length && b.content_length > 0) || (b.contentLength && parseInt(b.contentLength, 10) > 0)) ? 1 : 0;
                if (bHasLen !== aHasLen) return bHasLen - aHasLen;
                return (b.bitrate || 0) - (a.bitrate || 0);
            });

            return sorted[0] || valid[0];
        };

        // Prefer audio-only progressive (e.g., itag 140 m4a) over muxed video+audio (itag 18) — avoids 360p remux waste
        const pickLegacyProgressive = (fmts) => {
            if (!fmts || !fmts.length) return null;
            // Ensure SABR fallback only selects formats with valid audio containers (audio/mp4, audio/webm)
            const valid = fmts.filter((f) => isDecipherable(f) && hasValidAudioContainer(f));
            if (!valid.length) return null;
            // Keep isAudioFormat filtering but add explicit check for legacy audio-only before video+audio
            const audioOnly = valid.filter((f) => isAudioFormat(f) && isAudioOnlyProgressive(f));
            if (audioOnly.length) return [...audioOnly].sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0))[0];
            const audioMimeOnly = valid.filter((f) => isAudioFormat(f) && !f.has_video);
            if (audioMimeOnly.length) return [...audioMimeOnly].sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0))[0];
            // No audio-only progressive: fallback to muxed (has_audio) — caller must set ext correctly and log muxed
            const muxed = valid.filter((f) => f.has_audio);
            if (muxed.length) return [...muxed].sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0))[0];
            return valid[0];
        };

        const hasDirectOrDecipherableAudio = (r) => {
            if (!r || !r.streaming_data) return false;
            const sd = r.streaming_data;
            const all = [...(sd.adaptive_formats || []), ...(sd.formats || [])];
            return all.some((f) => isAudioFormat(f) && isDecipherable(f));
        };

        // Audio-only OPUS (typically itag 251), which is a third URL class
        // distinct from both of the ones we had been choosing between.
        //
        // Why it now exists, from the device report of 2026-09-27
        // (yF9nmg_jHNs). Every attempt on that track failed, and the ladder
        // explains why:
        //
        //   adaptive m4a  itag 140 -> 403 at byte 0   (IOS and ANDROID_VR)
        //   muxed mp4     itag 18  -> truncated 75s of 216s, all advertised bytes
        //                                received and 416 on every range mechanism
        //                                (ANDROID_VR and ANDROID)
        //
        // and the report also recorded `ANDROID_VR ... opusWithUrl=2` — two
        // audio-only opus streams with usable urls that we never once requested,
        // because scoreFormat ranks itag 140 above opus and nothing ever asked
        // for the other one. The owner had already asked why we deprioritised
        // opus given we can decode it; the honest answer then was that we could
        // not measure whether the edge serves it. Now we can at least try.
        //
        // NOT promoted globally, and deliberately. Adaptive m4a and adaptive opus
        // share a delivery path, so if the 403 is a client/token binding rather
        // than a per-format one, opus will be refused the same way and this rung
        // buys nothing. The prior is genuinely uncertain — that is why it is a
        // measured attempt rather than a reordering, and why the report counts
        // `opusWithUrl` so a second failure is as legible as the first.
        //
        // The upside if it does work is real: opus here is audio-ONLY, so unlike
        // the muxed fallback there is no 360p video remuxing waste, and it plays
        // through the project's own OpusSource rather than rodio.
        const pickOpusAudio = (fmts) => {
            if (!fmts || !fmts.length) return null;
            const valid = fmts.filter((f) => isDecipherable(f)
                && isAudioFormat(f)
                && !f.has_video
                && /opus/i.test(String(f.mime_type || '') + String(f.mimeType || '') + String(f.codecs || '')));
            if (!valid.length) return null;
            // Highest bitrate wins: the point of asking for opus at all is
            // quality, so taking the low-bitrate member of the set would be a
            // worse answer than the m4a we just failed to fetch.
            return [...valid].sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0))[0];
        };

        // F7 SABR-only fallback: 2026 WEB client often returns SABR-only (only
        // serverAbrStreamingUrl, adaptive_formats URLs missing) but legacy
        // progressive formats[18] (360p) remain usable. FreeTube#6977.
        const hasLegacyProgressiveFallback = (r) => {
            if (!r || !r.streaming_data) return false;
            const fmts = r.streaming_data.formats || [];
            if (!fmts.length) return false;
            // Ensure SABR fallback only selects formats with valid audio containers (audio/mp4, audio/webm)
            const valid = fmts.filter((f) => isDecipherable(f) && hasValidAudioContainer(f));
            if (!valid.length) return false;
            // Explicit check: prefer audio-only progressive if available (e.g., itag 140 m4a audio) over video+audio 18
            if (valid.some((f) => isAudioFormat(f) && isAudioOnlyProgressive(f))) return true;
            if (valid.some((f) => isAudioFormat(f) && !f.has_video)) return true;
            // Fallback: any decipherable progressive (muxed itag 18) — handles WEB mapping where has_audio may be false (video/mp4)
            return valid.some(isDecipherable);
        };

        // 1. First attempt: Direct raw player API query.
        //
        // Clients fall into three groups, and the order is those groups:
        //
        //   SERVABLE  — web-family. These are the only clients a BotGuard/WEB
        //               token is valid on, so while we hold one they lead.
        //   TOKEN_FREE — need no PO token at all. They lead when we hold none.
        //   UNMINTABLE — need a DroidGuard/iOSGuard token we cannot produce, so
        //               they are tried last. Kept, not deleted: `ios` does
        //               resolve and does return real audio urls, so this is a
        //               prediction of GVS failure rather than an observation of
        //               one, and the client report will settle it.
        //
        // `tv` is in TOKEN_FREE but must not lead: the guide's cell reads "All
        // formats DRM'd if cookies (logged-in or active guest) aren't passed",
        // and we send no account cookies, whereas `android_vr` carries no such
        // caveat and was the client a device report showed returning real audio
        // (22 adaptive / 4 with urls). So ANDROID_VR is the better first bet.
        //
        // `web_safari` was here and has been REMOVED. It is not a client name
        // the vendored InnerTube library knows: `ui/vendor/youtubei.esm.mjs`
        // validates the name against a 15-entry allowlist and throws
        // `Invalid client: WEB_SAFARI` otherwise, so it cost a failed round trip
        // on every resolve and could never return a result. Measured, from the
        // device client report: `WEB_SAFARI: error ... err=Invalid client:
        // WEB_SAFARI` in 8ms. The allowlist is IOS, WEB, MWEB, YTKIDS, YTMUSIC,
        // ANDROID, ANDROID_VR, VISIONOS, YTSTUDIO_ANDROID, YTMUSIC_ANDROID, TV,
        // TV_SIMPLY, TV_EMBEDDED, WEB_EMBEDDED, WEB_CREATOR.
        //
        // VISIONOS leads the token-free tier as the preferred client: it requires
        // no PO token, needs no BotGuard decipher, and returns pure audio streams
        // (itag 140 m4a / itag 251 opus) directly without falling back to muxed 360p.
        const SERVABLE_CLIENTS = ['MWEB', 'WEB'];
        const TOKEN_FREE_CLIENTS = ['VISIONOS'];
        const UNMINTABLE_CLIENTS = ['IOS', 'ANDROID'];
        const orderedClients = opts.poToken
            ? [...SERVABLE_CLIENTS, ...TOKEN_FREE_CLIENTS, ...UNMINTABLE_CLIENTS]
            : [...TOKEN_FREE_CLIENTS, ...SERVABLE_CLIENTS, ...UNMINTABLE_CLIENTS];
        // 2026 Jio sn-gwpa-cived gates TV too — caller may exclude TV on 403 retry (ANDROID, or MWEB/WEB).
        // Keep const orderedClients for test regex; apply caller overrides via effective list.
        let effectiveOrderedClients = [...orderedClients];
        // Allow caller (downloads.js 403 auto-retry) to exclude a client or force rotation
        if (opts.excludeClient) {
            const ex = String(opts.excludeClient).toUpperCase();
            effectiveOrderedClients = effectiveOrderedClients.filter((c) => c.toUpperCase() !== ex);
        }
        if (Array.isArray(opts.excludeClients) && opts.excludeClients.length) {
            const set = new Set(opts.excludeClients.map((c) => String(c).toUpperCase()));
            effectiveOrderedClients = effectiveOrderedClients.filter((c) => !set.has(c.toUpperCase()));
        }
        if (opts.forceClient) {
            const fc = String(opts.forceClient).toUpperCase();
            effectiveOrderedClients = [fc];
        }
        // A client that can only offer the legacy muxed progressive (itag 18) is a
        // last resort: the muxed 360p rendition is what the SABR window truncates,
        // and the bytes it reports as `clen` are the whole window. Because all
        // clients are raced with `Promise.any`, simply answering *first* used to
        // win - so a SABR-only client beat a slower client that had a real
        // audio-only url. Hold such a result back briefly to give the genuine
        // audio urls a head start, and fall back to it if none arrives.
        const LEGACY_RESULT_DELAY_MS = 1200;
        // Support orderedClients override for deterministic retry (downloads.js passes remaining)
        if (Array.isArray(opts.orderedClients) && opts.orderedClients.length) {
            effectiveOrderedClients = [...opts.orderedClients];
        }
        if (client.actions?.execute && effectiveOrderedClients.length > 0) {
            try {
                const executeClient = async (cl) => {
                    const t0 = Date.now();
                    const entry = {
                        client: cl,
                        phase: 'actions.execute',
                        chosen: false,
                        ok: false,
                        legacyProgressive: false,
                        status: null,
                        reason: null,
                        adaptive: 0,
                        progressive: 0,
                        adaptiveWithUrl: 0,
                        audioWithUrl: 0,
                        progressiveWithUrl: 0,
                        audioOnlyWithUrl: 0,
                        opusWithUrl: 0,
                        sabrStreamingUrl: false,
                        ms: 0,
                    };
                    clientReport.push(entry);
                    try {
                        const raw = await client.actions.execute('/player', { videoId, client: cl });
                        const serverAbrUrl = (r) => r?.data?.streamingData?.serverAbrStreamingUrl || r?.streamingData?.serverAbrStreamingUrl || null;
                        const st = raw?.data?.playabilityStatus?.status;
                        const sd = raw?.data?.streamingData;
                        const totalFormats = (sd?.adaptiveFormats?.length || 0) + (sd?.formats?.length || 0);
                        const rawAdapt = sd?.adaptiveFormats || [];
                        const urlOf = (f) => Boolean(f && (f.url || f.signatureCipher || f.cipher));
                        entry.status = st ?? null;
                        entry.adaptive = rawAdapt.length;
                        entry.progressive = (sd?.formats?.length || 0);
                        entry.adaptiveWithUrl = rawAdapt.filter(urlOf).length;
                        entry.audioWithUrl = rawAdapt.filter((f) => String(f.mimeType || '').startsWith('audio/') && urlOf(f)).length;
                        // Whether the MUXED progressive formats carry a url.
                        // This is not redundant with `progressive`, and the gap
                        // was load-bearing: downloads.js decides which client is
                        // worth retrying by asking `audioWithUrl > 0`, which only
                        // counts ADAPTIVE audio. A client whose sole usable url is
                        // the muxed progressive itag 18 therefore scores zero and
                        // gets locked out as a dead end — and on the device
                        // (2026-09-26) ANDROID was exactly that client, and the
                        // only one that has ever completed a download. The
                        // filter could not see the path that worked because the
                        // report never recorded it.
                        entry.progressiveWithUrl = (sd?.formats || []).filter(urlOf).length;
                        // How many AUDIO-ONLY urls this client is handing out, and
                        // how many of those are opus. Reported rather than ranked,
                        // because "we can decode opus" says nothing about whether
                        // the edge will serve an opus url — and on the one network
                        // we have data for, the only url that ever downloaded was
                        // the muxed itag 18. This is the number that would settle
                        // whether opus is worth promoting.
                        const audioOnlyUrls = rawAdapt.filter((f) => String(f.mimeType || '').startsWith('audio/') && urlOf(f));
                        entry.audioOnlyWithUrl = audioOnlyUrls.length;
                        entry.opusWithUrl = audioOnlyUrls.filter((f) => /opus/i.test(String(f.mimeType || '') + String(f.codecs || ''))).length;
                        entry.sabrStreamingUrl = Boolean(sd?.serverAbrStreamingUrl);
                        // A client that answered but exposed only SABR metadata is
                        // materially different from one that returned real CDN urls.
                        if (entry.sabrStreamingUrl && entry.audioWithUrl === 0 && entry.progressiveWithUrl === 0) {
                            entry.reason = 'sabr-only';
                        } else if (entry.adaptive > 0 && entry.adaptiveWithUrl === 0 && entry.progressiveWithUrl === 0) {
                            entry.reason = 'adaptive-urls-missing';
                        } else if (entry.audioWithUrl === 0 && entry.progressiveWithUrl > 0) {
                            // Servable, but only through the muxed path. Worth
                            // naming, because this is the shape that produced the
                            // one success we have, and it reads as a failure next
                            // to a client with adaptive audio urls.
                            entry.reason = 'progressive-only';
                        }
                        console.log(`[YouTubeResolver] actions.execute('${cl}') -> status: ${st}, formats: ${totalFormats}, adaptiveWithUrl: ${entry.adaptiveWithUrl}, audioWithUrl: ${entry.audioWithUrl}, sabr: ${entry.sabrStreamingUrl}`);
                        if (sd && (sd.adaptiveFormats?.length || sd.formats?.length)) {
                            const adapt = (sd.adaptiveFormats || []).map((f) => ({
                                ...f,
                                itag: f.itag,
                                mime_type: f.mimeType,
                                bitrate: f.bitrate,
                                url: f.url,
                                signature_cipher: f.signatureCipher || f.cipher,
                                has_audio: Boolean(f.mimeType?.startsWith('audio/') || f.audioQuality),
                                has_video: Boolean(f.mimeType?.startsWith('video/')),
                                content_length: f.contentLength ? parseInt(f.contentLength, 10) : undefined,
                            }));
                            const fmts = (sd.formats || []).map((f) => ({
                                ...f,
                                itag: f.itag,
                                mime_type: f.mimeType,
                                bitrate: f.bitrate,
                                url: f.url,
                                signature_cipher: f.signatureCipher || f.cipher,
                                has_audio: Boolean(f.mimeType?.startsWith('audio/') || f.audioQuality),
                                has_video: Boolean(f.mimeType?.startsWith('video/')),
                                content_length: f.contentLength ? parseInt(f.contentLength, 10) : undefined,
                            }));
                            const vd = raw?.data?.videoDetails || {};
                            const uws = raw?.data?.playerConfig?.mediaCommonConfig?.mediaUstreamerRequestConfig?.videoPlaybackUstreamerConfig || null;
                            const parsed = {
                                basic_info: {
                                    id: videoId,
                                    title: vd.title || 'YouTube Track',
                                    author: vd.author,
                                    channel_id: vd.channelId,
                                    duration: vd.lengthSeconds ? parseInt(vd.lengthSeconds, 10) : undefined,
                                    thumbnail: vd.thumbnail?.thumbnails || [],
                                },
                                streaming_data: {
                                    adaptive_formats: adapt,
                                    formats: fmts,
                                    server_abr_streaming_url: raw?.data?.streamingData?.serverAbrStreamingUrl || null,
                                },
                                player_config: uws ? {
                                    media_common_config: {
                                        media_ustreamer_request_config: {
                                            video_playback_ustreamer_config: uws,
                                        },
                                    },
                                } : undefined,
                            };
                            if (hasDirectOrDecipherableAudio(parsed)) {
                                entry.ok = true;
                                entry.reason = entry.reason || 'audio-url';
                                return { info: parsed, winningClient: cl, report: entry };
                            }
                            // SABR-only fallback: allow legacy progressive formats[18] even
                            // when adaptive_formats URLs are missing (FreeTube#6977).
                            // WEB 2026 often returns only serverAbrStreamingUrl for DASH,
                            // but formats still contains 360p progressive with url/cipher.
                            if (hasLegacyProgressiveFallback(parsed)) {
                                entry.ok = true;
                                entry.legacyProgressive = true;
                                entry.reason = 'legacy-progressive';
                                console.log(`[YouTubeResolver] actions.execute('${cl}') SABR-only fallback: using legacy progressive formats`);
                                await new Promise((resolve) => setTimeout(resolve, LEGACY_RESULT_DELAY_MS));
                                return { info: parsed, winningClient: cl, report: entry };
                            }
                            // SABR-only payload: no direct CDN url, but the
                            // server handed us an ABR-streaming endpoint and
                            // ustreamer config. This is a viable payload —
                            // return it and let the final !streamUrl branch
                            // route to the SABR downloader.
                            if (serverAbrUrl(raw) && raw?.data?.playerConfig) {
                                entry.ok = true;
                                entry.reason = 'sabr-only';
                                console.log(`[YouTubeResolver] actions.execute('${cl}') SABR-only: returning metadata for SABR download`);
                                return { info: parsed, winningClient: cl, report: entry };
                            }
                            entry.reason = entry.reason || 'no-usable-audio';
                        }
                    } catch (e) {
                        entry.error = e?.message || String(e);
                        entry.reason = entry.reason || 'error';
                        console.error(`[YouTubeResolver] actions.execute('${cl}') error:`, e.message);
                        lastErr = e;
                    } finally {
                        entry.ms = Date.now() - t0;
                    }
                    throw new Error(`Client '${cl}' produced no usable stream`);
                };

                for (const cl of effectiveOrderedClients) {
                    try {
                        const res = await executeClient(cl);
                        if (res && res.info) {
                            info = res.info;
                            winningClient = res.winningClient;
                            if (res.report) res.report.chosen = true;
                            break;
                        }
                    } catch (e) {
                        lastErr = e;
                    }
                }
            } catch (e) {
                lastErr = e;
            }
        }

        // 2. Second attempt: High-level Innertube getInfo fallback (same PO-token-aware order)
        if (!info && effectiveOrderedClients.length > 0) {
            const clientNames = effectiveOrderedClients;
            try {
                const getInfoClient = async (cl) => {
                    const t0 = Date.now();
                    const entry = {
                        client: cl,
                        phase: 'getInfo',
                        chosen: false,
                        ok: false,
                        legacyProgressive: false,
                        status: null,
                        reason: null,
                        adaptive: 0,
                        progressive: 0,
                        adaptiveWithUrl: 0,
                        audioWithUrl: 0,
                        progressiveWithUrl: 0,
                        audioOnlyWithUrl: 0,
                        opusWithUrl: 0,
                        sabrStreamingUrl: false,
                        ms: 0,
                    };
                    clientReport.push(entry);
                    try {
                        const res = await client.getInfo(videoId, { client: cl });
                        if (res && res.streaming_data) {
                            const sd = res.streaming_data;
                            const adapt = sd.adaptive_formats || [];
                            const candidates = [...adapt, ...(sd.formats || [])];
                            const urlOf = (f) => Boolean(f && (f.url || f.signature_cipher || f.cipher));
                            entry.adaptive = adapt.length;
                            entry.progressive = (sd.formats || []).length;
                            entry.adaptiveWithUrl = adapt.filter(urlOf).length;
                            entry.audioWithUrl = adapt.filter((f) => isAudioFormat(f) && urlOf(f)).length;
                            // Same gap as the actions.execute path: `audioWithUrl`
                            // counts adaptive audio only, so a client that can
                            // serve purely through the muxed progressive url reads
                            // as unable to serve at all. See the long note there.
                            entry.progressiveWithUrl = (sd.formats || []).filter(urlOf).length;
                            const audioOnlyUrls = adapt.filter((f) => isAudioFormat(f) && !f.has_video && urlOf(f));
                            entry.audioOnlyWithUrl = audioOnlyUrls.length;
                            entry.opusWithUrl = audioOnlyUrls.filter((f) => /opus/i.test(String(f.mime_type || '') + String(f.mimeType || '') + String(f.codecs || ''))).length;
                            if (candidates.length > 0) {
                                if (hasDirectOrDecipherableAudio(res)) {
                                    entry.ok = true;
                                    entry.reason = 'audio-url';
                                    return { info: res, winningClient: cl, report: entry };
                                }
                                // SABR-only fallback for getInfo path too (FreeTube#6977)
                                if (hasLegacyProgressiveFallback(res)) {
                                    entry.ok = true;
                                    entry.legacyProgressive = true;
                                    entry.reason = 'legacy-progressive';
                                    console.log(`[YouTubeResolver] getInfo('${cl}') SABR-only fallback: using legacy progressive formats`);
                                    await new Promise((resolve) => setTimeout(resolve, LEGACY_RESULT_DELAY_MS));
                                    return { info: res, winningClient: cl, report: entry };
                                }
                                // SABR-only payload: no direct CDN url, but the
                                // server handed us an ABR-streaming endpoint and
                                // ustreamer config. This is a viable payload —
                                // return it and let the final !streamUrl branch
                                // route to the SABR downloader.
                                if (res.streaming_data?.server_abr_streaming_url && res.player_config) {
                                    entry.ok = true;
                                    entry.reason = 'sabr-only';
                                    console.log(`[YouTubeResolver] getInfo('${cl}') SABR-only: returning metadata for SABR download`);
                                    return { info: res, winningClient: cl, report: entry };
                                }
                                entry.reason = 'no-usable-audio';
                            } else {
                                entry.reason = 'no-formats';
                            }
                        } else {
                            entry.reason = 'no-streaming-data';
                        }
                    } catch (e) {
                        entry.error = e?.message || String(e);
                        entry.reason = entry.reason || 'error';
                        lastErr = e;
                    } finally {
                        entry.ms = Date.now() - t0;
                    }
                    throw new Error(`getInfo('${cl}') produced no usable stream`);
                };

                for (const cl of clientNames) {
                    try {
                        const res = await getInfoClient(cl);
                        if (res && res.info) {
                            info = res.info;
                            winningClient = res.winningClient;
                            if (res.report) res.report.chosen = true;
                            break;
                        }
                    } catch (e) {
                        lastErr = e;
                    }
                }
            } catch (e) {
                lastErr = e;
            }
        }

        if (!info) {
            try {
                const bi = await client.getBasicInfo(videoId);
                if (bi && bi.streaming_data) info = bi;
            } catch (e) {
                console.warn('[YouTubeResolver] getBasicInfo fallback failed:', e?.message || e);
            }
        }

        if (!info) {
            const msg = `Failed to retrieve video stream: ${lastErr?.message || 'Video unavailable'} (videoId=${videoId}, tried 6 InnerTube clients; last status was checked via actions.execute/getInfo — client report: ${formatClientReport(clientReport)}${mintReport ? `; mint report: ${mintDiag.formatMintReportLine(mintReport)}` : ''}; ensure device has network + valid YouTube cookie/PO token if age-restricted)`;
            console.error(`DIAGNOSTIC youtube_resolve_failed videoId=${videoId} error=${msg} lastErr=${lastErr?.message || lastErr}`);
            console.error(lastErr);
            throw throwWithDiag(new Error(msg));
        }

        const bi = info.basic_info || {};
        const sd = info.streaming_data || {};
        const allCandidates = [...(sd.adaptive_formats || []), ...(sd.formats || [])];
        const audioCandidates = allCandidates.filter((f) => isAudioFormat(f));
        console.log(`[YouTubeResolver] Resolved info for ${videoId}: all formats=${allCandidates.length}, audio candidates=${audioCandidates.length}`);

        const container = opts.container === 'mp4' || opts.container === 'webm' ? opts.container : null;
        const quality = opts.quality || 'best';
        let fmt = null;
        // True when we had to fall back to the SABR-only legacy progressive
        // (muxed 360p itag 18). Those URLs are served by the SABR endpoint,
        // which routinely returns a *partial* media resource whose container
        // header still advertises the full track length — the download then
        // completes at 100% of the advertised bytes while holding only part of
        // the audio. Callers retry truncated downloads with
        // `avoidLegacyProgressive` so a different client must produce a real
        // audio-only stream.
        let used_legacy_progressive = false;
        // A retry that already got a short legacy stream refuses the fallback
        // entirely: better to fail loudly than to re-download the same 99s.
        // Refuse a legacy-progressive fallback ONLY when this attempt is the
        // same client that already produced a short stream. The truncation we
        // are recovering from is a SABR *window* — a property of the response,
        // not of the muxed container — so the same itag 18 served by a
        // different client can be complete. Refusing the format outright
        // (the old behaviour) meant that once any attempt truncated, no client
        // could ever deliver a file, which is strictly worse for the user than a
        // complete 360p track that plays to the end.
        const truncated_client = String(opts.truncatedClient || opts.truncated_client || '').toUpperCase();
        const refuse_legacy_for_this_client =
            Boolean(opts.avoidLegacyProgressive) && (!truncated_client || truncated_client === String(winningClient || '').toUpperCase());
        const allow_legacy_progressive = !refuse_legacy_for_this_client;

        if (typeof info.chooseFormat === 'function') {
            // rodio 0.22.2 lacks opus — prefer m4a/mp4 (itag 140) over webm/opus to avoid DecodeError
            const attempts = container ? [container, null] : ['mp4', null, 'webm'];
            for (const c of attempts) {
                if (fmt) break;
                const attempt = { type: 'audio', quality };
                if (c) attempt.format = c;
                try {
                    const cand = info.chooseFormat(attempt);
                    if (cand && (cand.url || cand.signature_cipher || cand.cipher)) fmt = cand;
                } catch (_) {}
            }
        }

        // Explicit request for the muxed progressive path, used as a RESCUE by the
        // 403 retry rather than as a default.
        //
        // Why it exists, from the device report of 2026-09-26: the one download
        // that succeeded came through the muxed itag 18 from ANDROID, while the
        // adaptive audio-only urls (itag 140) from IOS and ANDROID_VR were both
        // refused at byte 0. `scoreFormat` ranks itag 140 highest, but that
        // ranking was written to keep rodio away from webm/opus — it encodes
        // decodability, not whether the CDN will serve the url. Both can be true
        // at once and then the top-ranked format is the unusable one.
        //
        // Deliberately a fallback and not a re-ranking: when the adaptive url IS
        // servable it is better audio and this code never runs. It runs only
        // after a transfer has already been refused, so there is nothing to lose
        // by asking for the other format class.
        if (opts.forceLegacyProgressive || opts.force_legacy_progressive) {
            if (opts.forceOpusAudio || opts.force_opus_audio) {
                // Said out loud rather than resolved by precedence. The two
                // blocks below run in sequence and each assigns `fmt`, so before
                // the caller was fixed this was a silent last-one-wins: a stale
                // `forceOpusAudio` from an earlier retry rung overwrote the muxed
                // choice, and the device saw opus requested three times while the
                // ladder believed it had moved on. Measured 2026-09-29 on
                // yF9nmg_jHNs, attempts #2-#4 all `itag=251 ext=webm`.
                console.warn(`[YouTubeResolver] forceLegacyProgressive and forceOpusAudio are both set for ${videoId} (client=${winningClient}); honouring the muxed request. The caller should send only one.`);
            }
            const legacy = sd.formats && sd.formats.length ? pickLegacyProgressive(sd.formats) : null;
            if (legacy && isDecipherable(legacy)) {
                if (!allow_legacy_progressive) {
                    // This client already produced a SHORT stream on the muxed
                    // path, so asking again would re-download the same truncated
                    // file. Fall through to normal selection and let the caller
                    // rotate instead.
                    console.warn(`[YouTubeResolver] forceLegacyProgressive ignored for ${videoId} (client=${winningClient}): this client already produced a short legacy stream.`);
                } else {
                    used_legacy_progressive = true;
                    console.warn(`[YouTubeResolver] forceLegacyProgressive: using muxed progressive itag=${legacy.itag} for ${videoId} (client=${winningClient}) — the adaptive url was refused by the CDN.`);
                    fmt = legacy;
                }
            } else {
                // Said out loud, because it is the case that cannot be rescued:
                // IOS reported progressive=0 on every attempt, so a client with
                // no muxed format has nothing to fall back to and the retry must
                // fail visibly rather than silently re-resolving the same
                // adaptive url and 403ing again.
                console.warn(`[YouTubeResolver] forceLegacyProgressive UNAVAILABLE for ${videoId} (client=${winningClient}): no decipherable progressive format — this client cannot be rescued.`);
            }
        }

        // Explicit request for the audio-only OPUS stream — the third rung of
        // the retry ladder, after adaptive m4a and the muxed fallback. See
        // `pickOpusAudio` for the measurement that motivates it and for why it
        // is a rung rather than a reordering.
        if (opts.forceOpusAudio || opts.force_opus_audio) {
            if (fmt && used_legacy_progressive) {
                // The mirror of the guard above: a muxed request that has already
                // been honoured must not be undone by a stale opus flag.
                console.warn(`[YouTubeResolver] forceOpusAudio ignored for ${videoId} (client=${winningClient}): a legacy-progressive request was already honoured.`);
            } else {
                const opus = pickOpusAudio(sd.adaptive_formats || []);
                if (opus) {
                    console.warn(`[YouTubeResolver] forceOpusAudio: using audio-only opus itag=${opus.itag} bitrate=${opus.bitrate} for ${videoId} (client=${winningClient}) — adaptive m4a and the muxed fallback have both failed for this track.`);
                    fmt = opus;
                    used_legacy_progressive = false;
                } else {
                    // Said out loud, because a client with `opusWithUrl: 0` makes
                    // this rung a no-op and the retry would otherwise burn an
                    // attempt re-resolving the same two classes that just failed.
                    console.warn(`[YouTubeResolver] forceOpusAudio UNAVAILABLE for ${videoId} (client=${winningClient}): no decipherable audio-only opus format.`);
                }
            }
        }

        if (!fmt && audioCandidates.length > 0) {
            fmt = selectBestAudioFormat(audioCandidates, quality, container);
        }

        if (!fmt) {
            const validAll = allCandidates.filter((f) => isAudioFormat(f) || f.has_audio);
            fmt = selectBestAudioFormat(validAll, quality, container) || allCandidates[0];
        }

        // SABR-only final fallback: WEB 2026 may have adaptive_formats with no URLs
        // (only serverAbrStreamingUrl) but legacy progressive formats remain decipherable.
        // Prefer audio-only progressive (e.g., itag 140 m4a) over muxed video+audio (itag 18 360p, wasteful).
        if ((!fmt || (!fmt.url && !fmt.signature_cipher && !fmt.cipher && typeof fmt.decipher !== 'function')) && sd.formats && sd.formats.length) {
            const legacy = pickLegacyProgressive(sd.formats);
            if (legacy && isDecipherable(legacy)) {
                if (!allow_legacy_progressive) {
                    const diag = `Refusing SABR-only legacy progressive (itag=${legacy.itag}) for ${videoId}: a previous attempt already produced a short stream from it. Retry with another Innertube client or set youtube_po_token/cookie in Settings. Client report: ${formatClientReport(clientReport)}`;
                    console.error(`DIAGNOSTIC legacy_progressive_refused videoId=${videoId} itag=${legacy.itag}`);
                    const err = new Error(diag);
                    err.client_report = clientReport;
                    err.client_report_text = formatClientReport(clientReport);
                    throw throwWithDiag(err);
                }
                const isMuxed = Boolean(legacy.has_video);
                used_legacy_progressive = true;
                if (isMuxed) {
                    console.warn(`[YouTubeResolver] SABR-only final fallback: using MUXED progressive itag=${legacy.itag} mime=${legacy.mime_type} (video+audio 360p remux — wasteful, ext will be mp4). SABR streams are often PARTIAL: the file can finish at 100% of the advertised bytes while holding only part of the audio.`);
                } else {
                    console.log(`[YouTubeResolver] SABR-only final fallback: using legacy progressive itag=${legacy.itag} mime=${legacy.mime_type}`);
                }
                fmt = legacy;
            }
        }

        if (!fmt) {
            const diag = `No audio stream found for ${videoId}: all=${allCandidates.length} audioCandidates=${audioCandidates.length} streaming_data keys=${Object.keys(sd||{}).join(',')} (winningClient=${winningClient || 'none'}). This usually means YouTube returned no adaptive_formats — video may be private/age-restricted/region-blocked or Innertube throttling LOGIN_REQUIRED. Try another client or set youtube_cookie/po_token in Settings. Client report: ${formatClientReport(clientReport)}`;
            console.error(`DIAGNOSTIC no_audio_stream ${diag}`);
            const err = new Error(diag);
            err.client_report = clientReport;
            err.client_report_text = formatClientReport(clientReport);
            throw throwWithDiag(err);
        }

        let streamUrl = fmt.url;
        if (!streamUrl && typeof fmt.decipher === 'function' && client.session?.player) {
            try {
                streamUrl = await fmt.decipher(client.session.player);
            } catch (decErr) {
                console.warn('Decipher attempt failed on format:', decErr);
            }
        }

        if (!streamUrl) {
            // Fallback: iterate over all available formats looking for any decipherable audio stream
            for (const candidate of audioCandidates) {
                if (candidate) {
                    if (candidate.url) {
                        streamUrl = candidate.url;
                        fmt = candidate;
                        break;
                    }
                    if (typeof candidate.decipher === 'function' && client.session?.player) {
                        try {
                            const deciphered = await candidate.decipher(client.session.player);
                            if (deciphered) {
                                streamUrl = deciphered;
                                fmt = candidate;
                                break;
                            }
                        } catch (_) {}
                    }
                }
            }
        }

        // SABR-only second fallback: if still no URL, try legacy progressive formats
        // directly. Prefer audio-only progressive over muxed video+audio (itag 18).
        if (!streamUrl && sd.formats && sd.formats.length) {
            const orderedLegacy = (() => {
                const best = pickLegacyProgressive(sd.formats);
                if (!best) return [];
                const rest = sd.formats.filter((f) => f !== best && isDecipherable(f) && hasValidAudioContainer(f));
                const score = (f) => {
                    if (isAudioFormat(f) && isAudioOnlyProgressive(f)) return 0;
                    if (isAudioFormat(f) && !f.has_video) return 1;
                    if (f.has_audio) return 2;
                    return 3;
                };
                rest.sort((a, b) => score(a) - score(b) || (b.bitrate || 0) - (a.bitrate || 0));
                return [best, ...rest];
            })();
            for (const candidate of orderedLegacy) {
                if (!candidate) continue;
                const isMuxed = Boolean(candidate.has_video);
                if (!allow_legacy_progressive) {
                    const diag = `Refusing SABR-only legacy progressive (itag=${candidate.itag}) for ${videoId}: a previous attempt already produced a short stream from it. Retry with another Innertube client or set youtube_po_token/cookie in Settings.`;
                    console.error(`DIAGNOSTIC legacy_progressive_refused videoId=${videoId} itag=${candidate.itag}`);
                    throw throwWithDiag(new Error(diag));
                }
                used_legacy_progressive = true;
                if (candidate.url) {
                    if (isMuxed) console.warn(`[YouTubeResolver] SABR-only streamUrl fallback: using MUXED progressive url itag=${candidate.itag} mime=${candidate.mime_type} (video+audio, ext mp4 — wasteful)`);
                    else console.log(`[YouTubeResolver] SABR-only streamUrl fallback: using legacy progressive url itag=${candidate.itag}`);
                    streamUrl = candidate.url;
                    fmt = candidate;
                    break;
                }
                if (typeof candidate.decipher === 'function' && client.session?.player) {
                    try {
                        const deciphered = await candidate.decipher(client.session.player);
                        if (deciphered) {
                            if (isMuxed) console.warn(`[YouTubeResolver] SABR-only streamUrl fallback: deciphered MUXED progressive itag=${candidate.itag} (muxed, ext mp4 — wasteful)`);
                            else console.log(`[YouTubeResolver] SABR-only streamUrl fallback: deciphered legacy progressive itag=${candidate.itag}`);
                            streamUrl = deciphered;
                            fmt = candidate;
                            break;
                        }
                    } catch (_) {}
                }
                // signature_cipher case is handled in the next block via fmt.cipher,
                // but we can also try to promote candidate to fmt for that block
                if (candidate.signature_cipher || candidate.cipher) {
                    if (isMuxed) console.warn(`[YouTubeResolver] SABR-only streamUrl fallback: promoting MUXED progressive cipher itag=${candidate.itag} (muxed, ext mp4 — wasteful)`);
                    else console.log(`[YouTubeResolver] SABR-only streamUrl fallback: promoting legacy progressive cipher itag=${candidate.itag}`);
                    fmt = candidate;
                    break;
                }
            }
        }

        if (!streamUrl && (fmt.signature_cipher || fmt.cipher)) {
            // actions.execute path produced a plain object with cipher but no decipher()
            // method — decode and ask the player to decipher `s`/`n`.
            const cipherStr = fmt.signature_cipher || fmt.cipher;
            try {
                const params = new URLSearchParams(cipherStr);
                let url = params.get('url');
                const s = params.get('s');
                const sp = params.get('sp') || 'sig';
                if (url) {
                    url = decodeURIComponent(url);
                    if (s && client.session?.player) {
                        // Try youtubei's n/s decipher via player
                        let deciphered = s;
                        if (typeof client.session.player.decipher === 'function') {
                            try { deciphered = await client.session.player.decipher(s); } catch (_) {}
                        } else if (typeof client.session.player.ncode === 'function') {
                            try { deciphered = client.session.player.ncode(s); } catch (_) {}
                        }
                        const u = new URL(url);
                        u.searchParams.set(sp, deciphered);
                        streamUrl = u.toString();
                    } else if (url) {
                        streamUrl = url;
                    }
                }
            } catch (e) {
                console.warn('[YouTubeResolver] cipher decode failed:', e?.message || e);
            }
        }

        // n-parameter throttling: if URL contains &n=..., ask player to decipher n
        if (streamUrl && streamUrl.includes('&n=') && client.session?.player) {
            try {
                const u = new URL(streamUrl);
                const nVal = u.searchParams.get('n');
                if (nVal) {
                    let nDec = nVal;
                    const p = client.session.player;
                    if (typeof p.decipher === 'function') {
                        // Some players expose decipher for n as well
                        try { nDec = await p.decipher(nVal); } catch (_) {}
                    }
                    if (typeof p.ncode === 'function') {
                        try { nDec = p.ncode(nVal); } catch (_) {}
                    }
                    // youtubei's player often has `n` transform on `player.n`
                    if (nDec !== nVal) {
                        u.searchParams.set('n', nDec);
                        streamUrl = u.toString();
                    }
                }
            } catch (_) {}
        }

        // Expose retry metadata so downloads.js/core.js can auto-retry on 403 with next orderedClient
        // Use effectiveOrderedClients (respects excludeClient/forceClient) for retry rotation
        const _ord = (typeof effectiveOrderedClients !== 'undefined' ? effectiveOrderedClients : orderedClients);
        const winIdx = _ord.indexOf(winningClient);
        const retryClients = winIdx >= 0 ? _ord.slice(winIdx + 1) : _ord.filter((c) => c !== winningClient);

        // A PO token is *platform-bound* — see modules/pot_scope.js. Attaching
        // the BotGuard/WEB token we mint to an `ios`/`android`/`android_vr` URL
        // makes googlevideo answer 403 at byte 0, because the client-matched UA
        // (uaMap below) is then sent against a foreign token. The decision lives
        // in a dependency-free module so it is unit-tested, not just asserted.
        {
            const { applyPoTokenToUrl } = await import('./modules/pot_scope.js');
            const applied = applyPoTokenToUrl(streamUrl, {
                winningClient: winningClient,
                token: opts.poToken || opts.po_token || null,
                tokenIsWebBound: tokenIsWebBound,
            });
            streamUrl = applied.url;
            // The placement half of the mint story, and the half that decides
            // `minted-attached` vs `minted-stripped`. Without it, "a good Web
            // token was deliberately kept off an `ios` url" and "minting
            // produced nothing" produce byte-identical reports.
            if (mintReport) mintDiag.recordPotApply(mintReport, applied, winningClient);
            if (applied.action === 'attached') {
                console.log(`[YouTubeResolver] Appended pot to ${winningClient} googlevideo URL for ${videoId}`);
            } else if (applied.action === 'stripped') {
                console.warn(`[YouTubeResolver] Stripped pot from a ${winningClient} URL for ${videoId}: ${applied.detail}`);
            }
        }

        // SABR fallback: audio-only adaptive formats have no CDN url — the
        // server handed us an ABR-streaming endpoint instead. This branch is
        // taken after the normal direct-URL path failed, so no stream_url is
        // available to hand back.
        let sabrCfg = null;
        if (!streamUrl) {
            sabrCfg = buildSabrConfig(info, client, winningClient, opts, tokenIsWebBound);
        }
        if (!streamUrl && !sabrCfg) {
            const diag = `Unable to extract playable audio URL for ${videoId}: fmt keys=${fmt ? Object.keys(fmt).join(',') : 'no fmt'} url=${fmt?.url?'has url':''} cipher=${fmt?.signature_cipher||fmt?.cipher?'has cipher':''} decipher=${typeof fmt?.decipher} (winningClient=${winningClient}) — check that headers/UA match and n/s decipher succeeded; see logs above.`;
            console.error(`DIAGNOSTIC no_stream_url ${diag}`);
            throw throwWithDiag(new Error(diag));
        }

        const ext = this.extFromMime(fmt.mime_type);
        const title = String(bi.title || 'YouTube Audio').trim() || 'YouTube Audio';
        const thumb = this.pickThumb(bi.thumbnail);
        const totalRaw = (fmt.content_length ?? fmt.contentLength) ? Number(fmt.content_length || fmt.contentLength) : NaN;
        let total = isNaN(totalRaw) ? null : totalRaw;
        if (!total && streamUrl) {
            try {
                const u = new URL(streamUrl);
                const clen = u.searchParams.get('clen');
                if (clen && parseInt(clen, 10) > 0) total = parseInt(clen, 10);
            } catch (_) {}
        }
        let durationSecs = Number(bi.duration || bi.lengthSeconds || 0);
        if (!durationSecs && fmt?.approx_duration_ms) {
            durationSecs = Math.round(fmt.approx_duration_ms / 1000);
        }
        if (!durationSecs && streamUrl) {
            try {
                const u = new URL(streamUrl);
                const dur = u.searchParams.get('dur');
                if (dur && parseFloat(dur) > 0) durationSecs = Math.round(parseFloat(dur));
            } catch (_) {}
        }

        // Build headers matched to the InnerTube client that produced the URL
        // — googlevideo validates UA/Referer/Origin against the client context.
        const uaMap = {
            'VISIONOS': 'Mozilla/5.0 (Macintosh; Apple Silicon Mac OS X 14_4) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15',
            'IOS': 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1',
            'ANDROID': 'com.google.android.youtube/20.10.38 (Linux; U; Android 14; en_US; Pixel 8 Build/UD1A.230803.041)',
            'ANDROID_VR': 'com.google.android.apps.youtube.vr/1.56.42 (Linux; U; Android 14; en_US; Pixel 8 Build/UD1A.230803.041)',
            'TV': 'Mozilla/5.0 (ChromiumStylePlatform) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36',
            'MWEB': 'Mozilla/5.0 (Linux; Android 14; Mobile) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36',
            'WEB': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36',
            // The `WEB_SAFARI` entry that used to sit here is gone with the
            // client. Keeping a UA for a client the resolver cannot emit is how
            // the mismatch above happened in the first place: the entry made
            // `WEB_SAFARI` *look* wired up, so the invalid name survived review.
            // The invariant is now enforced by test instead — every client
            // `orderedClients` can emit must have an entry here, and anything
            // without one is a client we must not emit.
        };
        const headers = {
            'User-Agent': uaMap[winningClient] || uaMap['ANDROID'],
            'Referer': 'https://www.youtube.com/',
            'Origin': 'https://www.youtube.com',
            'Accept': '*/*',
            'Accept-Language': 'en-US,en;q=0.9',
        };

        try {
            const sessMod = await import('./modules/session.js').catch(() => null);
            if (sessMod && typeof sessMod.injectSessionHeaders === 'function') {
                Object.assign(headers, sessMod.injectSessionHeaders(headers));
            }
        } catch (_) {}

        if (!streamUrl && sabrCfg) {
            console.log(`[YouTubeResolver] No direct URL for ${videoId} (winningClient=${winningClient}) — using SABR instead (audio_itag=${sabrCfg.audio_itag ?? '?'})`);
            return {
                kind: 'sabr',
                sabr: sabrCfg,
                title,
                ext: 'm4a',
                total_bytes: null,
                duration: durationSecs || undefined,
                duration_secs: durationSecs || undefined,
                expected_duration_secs: durationSecs || undefined,
                thumbnail: thumb,
                platform: 'youtube',
                headers,
                client: winningClient,
                winningClient,
                orderedClients: [..._ord],
                retryClients,
                sabrFallback: true,
                selection: {
                    itag: sabrCfg.audio_itag ?? null,
                    mime: 'audio/mp4',
                    ext: 'm4a',
                    hasVideo: false,
                    audioOnly: true,
                    legacyProgressive: false,
                },
                client_report: clientReport,
                client_report_text: formatClientReport(clientReport),
                ...mintExtras(),
                videoId,
                originalUrl: url,
                resolveOpts: { ...opts },
            };
        }

        return {
            kind: 'track',
            stream_url: streamUrl,
            title,
            ext,
            total_bytes: total,
            duration: durationSecs,
            duration_secs: durationSecs,
            expected_duration_secs: durationSecs,
            thumbnail: thumb,
            platform: 'youtube',
            headers,
            client: winningClient,
            winningClient,
            orderedClients: [..._ord],
            retryClients,
            // True when the URL came from the SABR-only legacy progressive
            // path — such streams are routinely partial even though the
            // container header advertises the full length.
            sabrFallback: used_legacy_progressive,
            // What we actually picked, and how every client reacted.
            selection: {
                itag: fmt?.itag ?? null,
                mime: fmt?.mime_type ?? fmt?.mimeType ?? null,
                ext,
                hasVideo: Boolean(fmt?.has_video),
                audioOnly: Boolean(isAudioFormat(fmt) && !fmt?.has_video),
                legacyProgressive: used_legacy_progressive,
            },
            client_report: clientReport,
            client_report_text: formatClientReport(clientReport),
            // What the PO-token mint did, and where its token ended up. Same
            // channel as `client_report` on purpose: one thing to copy, and the
            // two are only interpretable together.
            ...mintExtras(),
            videoId,
            originalUrl: url,
            resolveOpts: { ...opts },
        };
    }

    async getPlaylist(playlistIdOrUrl, opts = {}) {
        const str = (playlistIdOrUrl || '').trim();
        const match = str.match(/[?&]list=([^&]+)/);
        const playlistId = match ? match[1] : str;
        const client = await this._client(opts);

        let playlist = null;
        try {
            playlist = await client.getPlaylist(playlistId);
        } catch (_) {
            if (client.music) {
                try { playlist = await client.music.getPlaylist(playlistId); } catch (_) {}
            }
        }
        if (!playlist) throw new Error('Playlist not found');

        const title = (playlist.info?.title || playlist.title || playlist.header?.title?.text) || 'YouTube Playlist';
        const author = (playlist.info?.author?.name || playlist.author || playlist.header?.author?.name) || '';
        const source = playlist.videos || playlist.contents || [];

        const items = [];
        for (const v of source) {
            let id = v.id || v.videoId;
            if (!id && v.url) {
                const m = v.url.match(/[?&]v=([^&]+)/);
                if (m) id = m[1];
            }
            if (!id) continue;
            const itemTitle = typeof v.title === 'string' ? v.title : (v.title?.text || String(v.title || 'Unknown Track'));
            const itemAuthor = typeof v.author === 'string' ? v.author : (v.author?.name || (v.artists && v.artists[0]?.name) || author || '');
            const itemDuration = v.duration?.seconds || v.duration_seconds || (typeof v.duration === 'number' ? v.duration : 0);
            const thumb = this.pickThumb(v.thumbnails || v.thumbnail);
            items.push({
                id: typeof id === 'string' ? id : id[1],
                url: `https://www.youtube.com/watch?v=${typeof id === 'string' ? id : id[1]}`,
                title: String(itemTitle).trim() || 'Unknown Track',
                channel: String(itemAuthor).trim(),
                duration: itemDuration,
                thumbnail: thumb,
            });
        }
        if (items.length === 0) throw new Error('Playlist contained no videos');
        return {
            id: playlistId,
            title: String(title).trim() || 'YouTube Playlist',
            author: String(author).trim(),
            items,
        };
    }

    async resolvePlaylist(rawUrl, opts = {}) {
        const pl = await this.getPlaylist(rawUrl, opts);
        return pl.items;
    }

    async search(query, opts = {}) {
        const q = (query || '').trim();
        if (!q) return [];
        const client = await this._client(opts);
        
        let res = null;
        try {
            res = await client.search(q);
        } catch (_) {
            if (client.music) {
                res = await client.music.search(q);
            }
        }
        if (!res) return [];

        let raw = [];
        if (Array.isArray(res.videos)) {
            raw = res.videos;
        } else if (Array.isArray(res.results)) {
            raw = res.results;
        } else if (Array.isArray(res.contents)) {
            raw = res.contents;
        } else if (Array.isArray(res)) {
            raw = res;
        }

        const out = [];
        for (const r of raw) {
            if (!r) continue;
            const id = r.id || r.videoId || r.video_id;
            if (!id || typeof id !== 'string') continue;

            let title = 'Unknown';
            if (typeof r.title === 'string' && r.title.trim()) {
                title = r.title.trim();
            } else if (typeof r.title?.text === 'string' && r.title.text.trim()) {
                title = r.title.text.trim();
            } else if (Array.isArray(r.title?.runs) && r.title.runs[0]?.text) {
                title = r.title.runs.map(run => run.text || '').join('').trim() || 'Unknown';
            } else if (r.name && typeof r.name === 'string') {
                title = r.name.trim();
            }

            let author = 'YouTube';
            if (typeof r.author === 'string' && r.author.trim()) {
                author = r.author.trim();
            } else if (typeof r.author?.name === 'string' && r.author.name.trim()) {
                author = r.author.name.trim();
            } else if (typeof r.author?.text === 'string' && r.author.text.trim()) {
                author = r.author.text.trim();
            } else if (Array.isArray(r.artists) && r.artists[0]?.name) {
                author = r.artists.map(a => a.name || '').filter(Boolean).join(', ').trim() || 'YouTube';
            } else if (r.channel && typeof r.channel === 'string' && r.channel.trim()) {
                author = r.channel.trim();
            } else if (r.channel && typeof r.channel?.name === 'string' && r.channel.name.trim()) {
                author = r.channel.name.trim();
            } else if (r.short_byline_text?.text) {
                author = String(r.short_byline_text.text).trim();
            } else if (Array.isArray(r.short_byline_text?.runs) && r.short_byline_text.runs[0]?.text) {
                author = r.short_byline_text.runs.map(rn => rn.text || '').join('').trim() || 'YouTube';
            }

            let durationSecs = 0;
            if (typeof r.duration?.seconds === 'number') {
                durationSecs = r.duration.seconds;
            } else if (typeof r.duration_seconds === 'number') {
                durationSecs = r.duration_seconds;
            } else if (typeof r.duration === 'number') {
                durationSecs = r.duration;
            } else if (typeof r.length_seconds === 'number' || typeof r.length_seconds === 'string') {
                durationSecs = parseInt(r.length_seconds, 10) || 0;
            }

            let durationText = '';
            if (typeof r.duration?.text === 'string' && r.duration.text.trim()) {
                durationText = r.duration.text.trim();
            } else if (typeof r.duration === 'string' && r.duration.trim()) {
                durationText = r.duration.trim();
            }

            if (!durationText && durationSecs > 0) {
                const m = Math.floor(durationSecs / 60);
                const s = Math.floor(durationSecs % 60);
                durationText = `${m}:${s < 10 ? '0' : ''}${s}`;
            } else if (durationText && (!durationSecs || durationSecs === 0)) {
                const parts = String(durationText).split(':').map(p => parseInt(p, 10));
                if (parts.every(p => !isNaN(p))) {
                    if (parts.length === 2) durationSecs = parts[0] * 60 + parts[1];
                    else if (parts.length === 3) durationSecs = parts[0] * 3600 + parts[1] * 60 + parts[2];
                }
            }

            const thumb = this.pickThumb(r.thumbnails || r.thumbnail || r.best_thumbnail);

            out.push({
                id: String(id),
                title: String(title).trim() || 'Unknown',
                channel: String(author).trim() || 'YouTube',
                duration: Number(durationSecs) || 0,
                duration_text: String(durationText || '').trim(),
                thumbnail: thumb || null,
                url: `https://www.youtube.com/watch?v=${id}`,
            });
            if (out.length >= 15) break;
        }
        return out;
    }

    hasValidAudioContainer(f) {
        if (!f || !f.mime_type) return false;
        const mime = String(f.mime_type).toLowerCase();
        return (
            mime.startsWith('audio/mp4') ||
            mime.startsWith('audio/webm') ||
            mime.startsWith('audio/m4a') ||
            mime.startsWith('audio/ogg') ||
            mime.startsWith('audio/opus') ||
            mime.startsWith('video/mp4') ||
            mime.startsWith('video/webm')
        );
    }

    hasValidAudioCodec(f) {
        if (!f) return false;
        const mime = String(f.mime_type || '').toLowerCase();
        return (
            mime.includes('opus') ||
            mime.includes('mp4a') ||
            mime.includes('aac') ||
            mime.includes('vorbis') ||
            mime.includes('flac') ||
            mime.startsWith('audio/mp4') ||
            mime.startsWith('audio/webm') ||
            mime.startsWith('audio/ogg')
        );
    }

    scoreFormat(fmt) {
        return scoreFormat(fmt);
    }

    selectBestAudioFormat(candidates, quality = 'best', targetContainer = null) {
        if (!candidates || !candidates.length) return null;
        const isDecipherable = (f) => Boolean(f && (f.url || f.signature_cipher || f.cipher || typeof f.decipher === 'function'));
        const valid = candidates.filter((f) => f && isDecipherable(f));
        if (!valid.length) return candidates[0] || null;

        const scoreFn = (f) => {
            let base = scoreFormat(f);
            const mimeL = String(f.mime_type || f.mimeType || '').toLowerCase();
            const isVideo = Boolean(f.has_video || mimeL.includes('video'));
            if (targetContainer === 'mp4' && !isVideo && (mimeL.includes('mp4') || mimeL.includes('m4a'))) {
                base += 0.5;
            } else if (targetContainer === 'webm' && !isVideo && (mimeL.includes('webm') || mimeL.includes('opus'))) {
                base += 0.5;
            }
            return base;
        };

        const sorted = [...valid].sort((a, b) => {
            // Audio-only formats (itag 140 / 251) strictly outrank muxed video+audio formats (itag 18)
            const aAudioOnly = ((a.has_audio && !a.has_video) || !a.has_video) ? 1 : 0;
            const bAudioOnly = ((b.has_audio && !b.has_video) || !b.has_video) ? 1 : 0;
            if (bAudioOnly !== aAudioOnly) return bAudioOnly - aAudioOnly;

            const diffScore = scoreFn(b) - scoreFn(a);
            if (diffScore !== 0) return diffScore;
            const aHasUrl = a.url ? 1 : 0;
            const bHasUrl = b.url ? 1 : 0;
            if (bHasUrl !== aHasUrl) return bHasUrl - aHasUrl;
            const aHasLen = ((a.content_length && a.content_length > 0) || (a.contentLength && parseInt(a.contentLength, 10) > 0)) ? 1 : 0;
            const bHasLen = ((b.content_length && b.content_length > 0) || (b.contentLength && parseInt(b.contentLength, 10) > 0)) ? 1 : 0;
            if (bHasLen !== aHasLen) return bHasLen - aHasLen;
            return (b.bitrate || 0) - (a.bitrate || 0);
        });

        return sorted[0] || valid[0];
    }

    pickAudioFormat(candidates, quality = 'best', targetContainer = null) {
        return this.selectBestAudioFormat(candidates, quality, targetContainer);
    }
}

window.AuralisYouTube = new YouTubeResolver();
// Expose scoreFormat globally for testing / debugging (rodio no opus — m4a preference)
if (typeof window !== 'undefined') {
    window.scoreFormat = scoreFormat;
    try { window.AuralisYouTube.scoreFormat = scoreFormat.bind(window.AuralisYouTube); } catch (_) {}
}
try { if (typeof globalThis !== 'undefined') globalThis.scoreFormat = scoreFormat; } catch (_) {}
try { if (typeof module !== 'undefined' && module.exports) module.exports.scoreFormat = scoreFormat; } catch (_) {}