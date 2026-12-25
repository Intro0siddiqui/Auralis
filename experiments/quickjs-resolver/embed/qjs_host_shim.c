#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "quickjs.h"

typedef int (*rust_http_cb_t)(const char *req_json, char **out_buf, size_t *out_len);
static rust_http_cb_t g_http_cb = NULL;

static uint8_t *load_file_bytes(const char *path, size_t *out_len) {
    FILE *f = fopen(path, "rb");
    if (!f) return NULL;
    fseek(f, 0, SEEK_END);
    long sz = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (sz < 0) { fclose(f); return NULL; }
    uint8_t *buf = (uint8_t *)malloc((size_t)sz + 1);
    if (!buf) { fclose(f); return NULL; }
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

static JSValue js_console_print(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    for (int i = 0; i < argc; i++) {
        if (i) putchar(' ');
        const char *s = JS_ToCString(ctx, argv[i]);
        if (s) { fputs(s, stdout); JS_FreeCString(ctx, s); }
    }
    putchar('\n');
    return JS_UNDEFINED;
}

static JSValue js_rust_http_fetch(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    (void)this_val;
    if (!g_http_cb || argc < 1) {
        return JS_ThrowInternalError(ctx, "http_fetch callback not registered or missing request JSON");
    }
    const char *req_json = JS_ToCString(ctx, argv[0]);
    char *out_buf = NULL;
    size_t out_len = 0;
    int rc = g_http_cb(req_json ? req_json : "{}", &out_buf, &out_len);
    if (req_json) JS_FreeCString(ctx, req_json);

    JSValue res = JS_UNDEFINED;
    if (out_buf && out_len > 0) {
        res = JS_NewStringLen(ctx, out_buf, out_len);
        free(out_buf);
    } else {
        res = JS_NewString(ctx, "");
    }
    if (rc != 0) {
        const char *msg = JS_ToCString(ctx, res);
        JSValue err = JS_ThrowInternalError(ctx, "%s", msg ? msg : "http_fetch failed");
        if (msg) JS_FreeCString(ctx, msg);
        JS_FreeValue(ctx, res);
        return err;
    }
    return res;
}

static void dump_exception(JSContext *ctx) {
    JSValue ex = JS_GetException(ctx);
    const char *s = JS_ToCString(ctx, ex);
    fprintf(stderr, "JS Exception: %s\n", s ? s : "(unknown)");
    if (s) JS_FreeCString(ctx, s);
    JSValue stack = JS_GetPropertyStr(ctx, ex, "stack");
    if (!JS_IsUndefined(stack)) {
        const char *st = JS_ToCString(ctx, stack);
        if (st) { fprintf(stderr, "%s\n", st); JS_FreeCString(ctx, st); }
    }
    JS_FreeValue(ctx, stack);
    JS_FreeValue(ctx, ex);
}

int auralis_js_run_module(const char *path, rust_http_cb_t cb) {
    g_http_cb = cb;
    JSRuntime *rt = JS_NewRuntime();
    if (!rt) return 1;
    JS_SetModuleLoaderFunc(rt, NULL, auralis_module_loader, NULL);

    JSContext *ctx = JS_NewContext(rt);
    if (!ctx) { JS_FreeRuntime(rt); return 2; }

    JSValue global = JS_GetGlobalObject(ctx);
    JSValue console = JS_NewObject(ctx);
    JS_SetPropertyStr(ctx, console, "log", JS_NewCFunction(ctx, js_console_print, "log", 1));
    JS_SetPropertyStr(ctx, console, "warn", JS_NewCFunction(ctx, js_console_print, "warn", 1));
    JS_SetPropertyStr(ctx, console, "error", JS_NewCFunction(ctx, js_console_print, "error", 1));
    JS_SetPropertyStr(ctx, global, "console", console);
    JS_SetPropertyStr(ctx, global, "__rust_http_fetch",
                      JS_NewCFunction(ctx, js_rust_http_fetch, "__rust_http_fetch", 1));
    JS_FreeValue(ctx, global);

    size_t buf_len = 0;
    uint8_t *buf = load_file_bytes(path, &buf_len);
    if (!buf) {
        fprintf(stderr, "Failed to load module: %s\n", path);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        return 3;
    }

    JSValue val = JS_Eval(ctx, (const char *)buf, buf_len, path, JS_EVAL_TYPE_MODULE);
    free(buf);

    int ret = 0;
    if (JS_IsException(val)) {
        dump_exception(ctx);
        ret = 4;
    } else {
        JS_FreeValue(ctx, val);
        JSContext *ctx1;
        for (;;) {
            int err = JS_ExecutePendingJob(rt, &ctx1);
            if (err == 0) break;
            if (err < 0) { dump_exception(ctx1); ret = 5; break; }
        }
    }

    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return ret;
}
