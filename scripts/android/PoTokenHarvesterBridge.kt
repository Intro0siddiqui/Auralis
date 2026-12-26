package com.auralis.v2

import android.annotation.SuppressLint
import android.app.Activity
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.View
import android.view.ViewGroup
import android.webkit.JavascriptInterface
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import androidx.annotation.Keep
import java.lang.ref.WeakReference
import java.util.concurrent.atomic.AtomicBoolean

/**
 * On-demand hidden Android WebView PO-token harvester.
 *
 * Mirrors the desktop Tauri WebView harvester in
 * `src/infrastructure/media/po_token_harvester.rs`:
 * - Spawns a single-flight invisible 1x1 WebView only when requested via JNI.
 * - Injects a fetch/XMLHttpRequest hook that intercepts YouTube watch-page
 *   `serviceIntegrityDimensions.poToken` and `VISITOR_DATA`.
 * - Reports the result back to Rust via `nativeSubmitHarvested` / `nativeFailHarvest`.
 * - Unconditionally tears down and destroys the WebView on completion, error,
 *   timeout, or activity destruction so idle memory stays near zero.
 */
@Keep
object PoTokenHarvesterBridge {
    private const val TAG = "AuralisPoHarvester"
    private const val JS_INTERFACE_NAME = "AuralisPoHarvester"
    private const val DEFAULT_TTL_SECS: Long = 8L * 3600L

    private val mainHandler = Handler(Looper.getMainLooper())
    private val isHarvesting = AtomicBoolean(false)

    @Volatile
    private var activityRef: WeakReference<Activity>? = null

    @Volatile
    private var activeWebView: WebView? = null

    @Volatile
    private var timeoutRunnable: Runnable? = null

    @Volatile
    private var activeCompleted: AtomicBoolean? = null

    @Keep
    @JvmStatic
    fun init(activity: Activity) {
        activityRef = WeakReference(activity)
    }

    @Keep
    @JvmStatic
    fun clear(activity: Activity) {
        if (activityRef?.get() === activity) {
            activityRef = null
            mainHandler.post { teardownWebView() }
        }
    }

    @Keep
    @JvmStatic
    external fun nativeSubmitHarvested(
        videoId: String,
        poToken: String,
        visitorData: String,
        ttlSecs: Long
    )

    @Keep
    @JvmStatic
    external fun nativeFailHarvest(
        videoId: String,
        error: String
    )

    /**
     * JavaScript hook injected into the hidden YouTube watch page.
     *
     * Matches `PO_HARVEST_HOOK_SCRIPT` in `po_token_harvester.rs`, routing the
     * intercepted token through the `@JavascriptInterface` object
     * `window.AuralisPoHarvester`.
     */
    private fun buildHookScript(expectedVideoId: String): String {
        val safeVid = expectedVideoId
            .replace("\\", "\\\\")
            .replace("'", "\\'")
            .replace("\n", "")
            .replace("\r", "")
        return """
            (() => {
                if (window.__auralisPoHookInstalled) return;
                window.__auralisPoHookInstalled = true;
                let reported = false;
                const fallbackVid = '$safeVid';
                const defaultTtlSecs = $DEFAULT_TTL_SECS;

                function notify(poToken, visitorData, vid) {
                    if (reported || !poToken) return;
                    try {
                        const resolvedVid =
                            vid ||
                            new URLSearchParams(window.location.search).get('v') ||
                            fallbackVid ||
                            '';
                        const resolvedVisitor =
                            visitorData ||
                            (window.ytcfg && typeof window.ytcfg.get === 'function'
                                ? window.ytcfg.get('VISITOR_DATA')
                                : '') ||
                            '';
                        if (window.$JS_INTERFACE_NAME &&
                            typeof window.$JS_INTERFACE_NAME.onPoTokenHarvested === 'function') {
                            reported = true;
                            window.$JS_INTERFACE_NAME.onPoTokenHarvested(
                                String(resolvedVid),
                                String(poToken),
                                String(resolvedVisitor),
                                defaultTtlSecs
                            );
                        }
                    } catch (_) {}
                }

                const _origFetch = window.fetch;
                if (typeof _origFetch === 'function') {
                    window.fetch = async function(...args) {
                        const [, cfg] = args;
                        if (cfg && typeof cfg.body === 'string') {
                            try {
                                const parsed = JSON.parse(cfg.body);
                                const pot = parsed && parsed.serviceIntegrityDimensions
                                    ? parsed.serviceIntegrityDimensions.poToken
                                    : null;
                                const vd = parsed && parsed.context && parsed.context.client
                                    ? parsed.context.client.visitorData
                                    : '';
                                if (pot) notify(pot, vd, parsed.videoId);
                            } catch (_) {}
                        }
                        return _origFetch.apply(this, args);
                    };
                }

                const _origSend = XMLHttpRequest.prototype.send;
                XMLHttpRequest.prototype.send = function(body) {
                    if (typeof body === 'string') {
                        try {
                            const parsed = JSON.parse(body);
                            const pot = parsed && parsed.serviceIntegrityDimensions
                                ? parsed.serviceIntegrityDimensions.poToken
                                : null;
                            const vd = parsed && parsed.context && parsed.context.client
                                ? parsed.context.client.visitorData
                                : '';
                            if (pot) notify(pot, vd, parsed.videoId);
                        } catch (_) {}
                    }
                    return _origSend.call(this, body);
                };
            })();
        """.trimIndent()
    }

    @Keep
    private class HarvesterJsInterface(
        private val requestedVideoId: String,
        private val completed: AtomicBoolean
    ) {
        @Keep
        @JavascriptInterface
        fun onPoTokenHarvested(
            videoId: String,
            poToken: String,
            visitorData: String,
            ttlSecs: Long
        ) {
            if (!completed.compareAndSet(false, true)) return
            val resolvedVid = if (videoId.isNotBlank()) videoId else requestedVideoId
            val resolvedTtl = if (ttlSecs > 0L) ttlSecs else DEFAULT_TTL_SECS
            Log.i(TAG, "Harvested PO token for $resolvedVid (len=${poToken.length})")
            try {
                nativeSubmitHarvested(resolvedVid, poToken, visitorData, resolvedTtl)
            } catch (t: Throwable) {
                Log.e(TAG, "nativeSubmitHarvested failed", t)
            } finally {
                mainHandler.post { teardownWebView() }
            }
        }

        @Keep
        @JavascriptInterface
        fun onHarvestError(videoId: String, error: String) {
            if (!completed.compareAndSet(false, true)) return
            val resolvedVid = if (videoId.isNotBlank()) videoId else requestedVideoId
            Log.w(TAG, "PO-token harvest error for $resolvedVid: $error")
            try {
                nativeFailHarvest(resolvedVid, error)
            } catch (t: Throwable) {
                Log.e(TAG, "nativeFailHarvest failed", t)
            } finally {
                mainHandler.post { teardownWebView() }
            }
        }
    }

    @SuppressLint("SetJavaScriptEnabled", "AddJavascriptInterface")
    @Keep
    @JvmStatic
    fun startHarvest(videoId: String, timeoutMs: Long) {
        val vid = videoId.trim()
        if (vid.isEmpty()) {
            safeNativeFail("", "videoId must not be empty")
            return
        }

        val activity = activityRef?.get()
        if (activity == null || activity.isFinishing || activity.isDestroyed) {
            safeNativeFail(vid, "MainActivity is unavailable for PO-token WebView harvest")
            return
        }

        if (!isHarvesting.compareAndSet(false, true)) {
            safeNativeFail(vid, "Another Android WebView PO-token harvest is already in progress")
            return
        }

        val completed = AtomicBoolean(false)
        activeCompleted = completed
        val effectiveTimeoutMs = timeoutMs.coerceAtLeast(1000L)

        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) {
                if (completed.compareAndSet(false, true)) {
                    safeNativeFail(vid, "Activity destroyed before WebView creation")
                }
                teardownWebView()
                return@runOnUiThread
            }

            try {
                destroyExistingWebViewLocked()

                val webView = WebView(activity).apply {
                    visibility = View.INVISIBLE
                    alpha = 0f
                    isFocusable = false
                    isFocusableInTouchMode = false
                    isClickable = false
                    layoutParams = FrameLayout.LayoutParams(1, 1)
                }

                webView.settings.apply {
                    javaScriptEnabled = true
                    domStorageEnabled = true
                    mediaPlaybackRequiresUserGesture = true
                    mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
                    cacheMode = WebSettings.LOAD_DEFAULT
                    databaseEnabled = false
                }

                val jsInterface = HarvesterJsInterface(vid, completed)
                webView.addJavascriptInterface(jsInterface, JS_INTERFACE_NAME)

                val hookScript = buildHookScript(vid)
                webView.webViewClient = object : WebViewClient() {
                    override fun onPageStarted(
                        view: WebView?,
                        url: String?,
                        favicon: android.graphics.Bitmap?
                    ) {
                        super.onPageStarted(view, url, favicon)
                        try {
                            view?.evaluateJavascript(hookScript, null)
                        } catch (_: Throwable) {}
                    }

                    override fun onPageFinished(view: WebView?, url: String?) {
                        super.onPageFinished(view, url)
                        try {
                            view?.evaluateJavascript(hookScript, null)
                        } catch (_: Throwable) {}
                    }

                    override fun onReceivedError(
                        view: WebView?,
                        request: WebResourceRequest?,
                        error: WebResourceError?
                    ) {
                        super.onReceivedError(view, request, error)
                        if (request?.isForMainFrame == true && completed.compareAndSet(false, true)) {
                            val desc = error?.description?.toString() ?: "Unknown WebView error"
                            Log.w(TAG, "Main frame load error for $vid: $desc")
                            safeNativeFail(vid, "WebView main frame error: $desc")
                            teardownWebView()
                        }
                    }
                }

                // Attach as a 1x1 invisible child so Chromium executes BotGuard timers and fetch.
                val root = activity.findViewById<ViewGroup>(android.R.id.content)
                root?.addView(webView)
                activeWebView = webView

                val runnable = Runnable {
                    if (completed.compareAndSet(false, true)) {
                        Log.w(TAG, "PO-token harvest timed out after ${effectiveTimeoutMs}ms for $vid")
                        safeNativeFail(vid, "Android WebView PO-token harvest timed out after ${effectiveTimeoutMs}ms")
                        teardownWebView()
                    }
                }
                timeoutRunnable = runnable
                mainHandler.postDelayed(runnable, effectiveTimeoutMs)

                val url = "https://www.youtube.com/watch?v=$vid"
                Log.i(TAG, "Starting hidden WebView PO-token harvest for $vid")
                webView.loadUrl(url)
            } catch (t: Throwable) {
                Log.e(TAG, "Failed to start hidden WebView PO-token harvest", t)
                if (completed.compareAndSet(false, true)) {
                    safeNativeFail(vid, "Failed to spawn Android harvester WebView: ${t.message}")
                }
                teardownWebView()
            }
        }
    }

    private fun safeNativeFail(videoId: String, error: String) {
        try {
            nativeFailHarvest(videoId, error)
        } catch (t: Throwable) {
            Log.e(TAG, "nativeFailHarvest failed", t)
        }
    }

    private fun destroyExistingWebViewLocked() {
        timeoutRunnable?.let { mainHandler.removeCallbacks(it) }
        timeoutRunnable = null

        val wv = activeWebView
        activeWebView = null
        if (wv != null) {
            try {
                wv.stopLoading()
            } catch (_: Throwable) {}
            try {
                wv.removeJavascriptInterface(JS_INTERFACE_NAME)
            } catch (_: Throwable) {}
            try {
                (wv.parent as? ViewGroup)?.removeView(wv)
            } catch (_: Throwable) {}
            try {
                wv.loadUrl("about:blank")
            } catch (_: Throwable) {}
            try {
                wv.destroy()
            } catch (_: Throwable) {}
        }
    }

    private fun teardownWebView() {
        destroyExistingWebViewLocked()
        activeCompleted = null
        isHarvesting.set(false)
    }
}
