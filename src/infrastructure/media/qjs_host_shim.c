#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "quickjs.h"

typedef int (*rust_http_cb_t)(void *user_data, const char *req_json, char **out_buf, size_t *out_len);
typedef void (*rust_result_cb_t)(void *user_data, const char *json, size_t len);

typedef struct {
    rust_http_cb_t http_cb;
    rust_result_cb_t result_cb;
    void *user_data;
} AuralisJsHost;

static uint8_t *load_file_bytes(const char *path, size_t *out_len) {
    FILE *f = fopen(path, "rb");
    if (!f) return NULL;
    fseek(f, 0, SEEK_END);
    long sz = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (sz < 0) {
        fclose(f);
        return NULL;
    }
    uint8_t *buf = (uint8_t *)malloc((size_t)sz + 1);
    if (!buf) {
        fclose(f);
        return NULL;
    }
    size_t n = fread(buf, 1, (size_t)sz, f);
    fclose(f);
    buf[n] = '\0';
    *out_len = n;
    return buf;
}

static JSModuleDef *auralis_module_loader(JSContext *ctx, const char *module_name, void *opaque) {
    (void)opaque;
    size_t buf_len = 0;
    uint8_t *buf = load_file_bytes(module_name, &buf_len);
    if (!buf) {
        JS_ThrowReferenceError(ctx, "could not load module '%s'", module_name);
        return NULL;
    }
    JSValue func_val = JS_Eval(ctx, (const char *)buf, buf_len, module_name,
                               JS_EVAL_TYPE_MODULE | JS_EVAL_FLAG_COMPILE_ONLY);
    free(buf);
    if (JS_IsException(func_val)) return NULL;
    JSModuleDef *m = (JSModuleDef *)JS_VALUE_GET_PTR(func_val);
    JS_FreeValue(ctx, func_val);
    return m;
}

static JSValue js_console_noop(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)ctx;
    (void)this_val;
    (void)argc;
    (void)argv;
    return JS_UNDEFINED;
}

static JSValue js_console_error(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    for (int i = 0; i < argc; i++) {
        if (i) fputc(' ', stderr);
        const char *s = JS_ToCString(ctx, argv[i]);
        if (s) {
            fputs(s, stderr);
            JS_FreeCString(ctx, s);
        }
    }
    fputc('\n', stderr);
    return JS_UNDEFINED;
}

static JSValue js_rust_http_fetch(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    AuralisJsHost *host = (AuralisJsHost *)JS_GetRuntimeOpaque(JS_GetRuntime(ctx));
    if (!host || !host->http_cb || argc < 1) {
        return JS_NewString(ctx, "{\"ok\":false,\"error\":\"http_fetch callback not registered or missing request JSON\"}");
    }
    const char *req_json = JS_ToCString(ctx, argv[0]);
    char *out_buf = NULL;
    size_t out_len = 0;
    int rc = host->http_cb(host->user_data, req_json ? req_json : "{}", &out_buf, &out_len);
    if (req_json) JS_FreeCString(ctx, req_json);

    JSValue res = JS_UNDEFINED;
    if (out_buf && out_len > 0) {
        res = JS_NewStringLen(ctx, out_buf, out_len);
        free(out_buf);
    } else {
        if (out_buf) free(out_buf);
        res = JS_NewString(ctx, rc == 0 ? "{}" : "{\"ok\":false,\"error\":\"http_fetch failed\"}");
    }
    return res;
}

static JSValue js_rust_set_result(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    AuralisJsHost *host = (AuralisJsHost *)JS_GetRuntimeOpaque(JS_GetRuntime(ctx));
    if (host && host->result_cb && argc >= 1) {
        size_t len = 0;
        const char *s = JS_ToCStringLen(ctx, &len, argv[0]);
        if (s) {
            host->result_cb(host->user_data, s, len);
            JS_FreeCString(ctx, s);
        }
    }
    return JS_UNDEFINED;
}

static void dump_exception(JSContext *ctx, AuralisJsHost *host) {
    JSValue ex = JS_GetException(ctx);
    const char *s = JS_ToCString(ctx, ex);
    fprintf(stderr, "[qjs_resolver] JS exception: %s\n", s ? s : "(unknown)");
    if (host && host->result_cb && s) {
        /* Fallback error report if entry script threw before calling __rust_set_result */
        size_t cap = strlen(s) + 64;
        char *buf = (char *)malloc(cap);
        if (buf) {
            /* Minimal JSON string escaping handled on Rust side via raw fallback if needed */
            int n = snprintf(buf, cap, "%s", s);
            if (n > 0) {
                host->result_cb(host->user_data, buf, (size_t)n);
            }
            free(buf);
        }
    }
    if (s) JS_FreeCString(ctx, s);
    JS_FreeValue(ctx, ex);
}

static JSValue eval_buf_nul(JSContext *ctx, const char *src, size_t len, const char *name, int flags) {
    char *nul = (char *)malloc(len + 1);
    if (!nul) return JS_ThrowOutOfMemory(ctx);
    memcpy(nul, src, len);
    nul[len] = '\0';
    JSValue val = JS_Eval(ctx, nul, len, name, flags);
    free(nul);
    return val;
}

int auralis_js_eval_resolver(
    const char *polyfill_src,
    size_t polyfill_len,
    const char *entry_src,
    size_t entry_len,
    const char *entry_name,
    const char *input_json,
    rust_http_cb_t http_cb,
    rust_result_cb_t result_cb,
    void *user_data
) {
    AuralisJsHost host;
    host.http_cb = http_cb;
    host.result_cb = result_cb;
    host.user_data = user_data;

    JSRuntime *rt = JS_NewRuntime();
    if (!rt) return 1;
    JS_SetRuntimeOpaque(rt, &host);
    JS_SetModuleLoaderFunc(rt, NULL, auralis_module_loader, NULL);

    JSContext *ctx = JS_NewContext(rt);
    if (!ctx) {
        JS_FreeRuntime(rt);
        return 2;
    }

    JSValue global = JS_GetGlobalObject(ctx);
    JSValue console = JS_NewObject(ctx);
    JS_SetPropertyStr(ctx, console, "log", JS_NewCFunction(ctx, js_console_noop, "log", 1));
    JS_SetPropertyStr(ctx, console, "warn", JS_NewCFunction(ctx, js_console_noop, "warn", 1));
    JS_SetPropertyStr(ctx, console, "error", JS_NewCFunction(ctx, js_console_error, "error", 1));
    JS_SetPropertyStr(ctx, global, "console", console);
    JS_SetPropertyStr(ctx, global, "__rust_http_fetch",
                      JS_NewCFunction(ctx, js_rust_http_fetch, "__rust_http_fetch", 1));
    JS_SetPropertyStr(ctx, global, "__rust_set_result",
                      JS_NewCFunction(ctx, js_rust_set_result, "__rust_set_result", 1));
    JS_SetPropertyStr(ctx, global, "__auralis_resolver_input",
                      JS_NewString(ctx, input_json ? input_json : "{}"));
    JS_FreeValue(ctx, global);

    int ret = 0;

    if (polyfill_src && polyfill_len > 0) {
        JSValue pv = eval_buf_nul(ctx, polyfill_src, polyfill_len, "qjs_polyfill.mjs", JS_EVAL_TYPE_GLOBAL);
        if (JS_IsException(pv)) {
            dump_exception(ctx, &host);
            ret = 3;
            goto cleanup;
        }
        JS_FreeValue(ctx, pv);
    }

    JSValue val = eval_buf_nul(ctx, entry_src, entry_len, entry_name ? entry_name : "resolver_entry.mjs",
                               JS_EVAL_TYPE_MODULE);
    if (JS_IsException(val)) {
        dump_exception(ctx, &host);
        ret = 4;
    } else {
        JS_FreeValue(ctx, val);
        JSContext *ctx1;
        for (;;) {
            int err = JS_ExecutePendingJob(rt, &ctx1);
            if (err == 0) break;
            if (err < 0) {
                dump_exception(ctx1, &host);
                ret = 5;
                break;
            }
        }
    }

cleanup:
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return ret;
}
