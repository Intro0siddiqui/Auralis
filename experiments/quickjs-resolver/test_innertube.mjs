import './polyfill.mjs';

await import('../../ui/vendor/youtubei.esm.mjs');
await import('../../ui/js/youtube.js');
await import('../../ui/js/modules/session.js');
await import('../../ui/js/modules/po_diagnostics.js');
await import('../../ui/js/modules/po_token.js');
await import('../../ui/js/modules/pot_scope.js');
console.log('PASS: all 6 Auralis JS modules loaded');

// 1. Verify runtime SSRF guards through JS bridge
for (const [label, url] of [
  ['non-HTTPS', 'http://www.youtube.com/'],
  ['non-allowlisted host', 'https://example.com/'],
  ['private/metadata IP', 'https://169.254.169.254/latest/meta-data/'],
]) {
  try {
    await globalThis.Auralis.bridge.invoke('http_fetch', { request: { url, method: 'GET' } });
    console.log(`FAIL: ${label} was NOT blocked!`);
  } catch (e) {
    console.log(`PASS: blocked ${label} -> ${e.message}`);
  }
}

// 2. Live InnerTube resolution using AuralisYouTube.resolve()
console.log('--- Running live AuralisYouTube.resolve() ---');
const t0 = performance.now();
try {
  const res = await globalThis.AuralisYouTube.resolve('https://www.youtube.com/watch?v=jNQXAC9IVRw');
  const dt = (performance.now() - t0).toFixed(1);
  console.log(`PASS: resolved in ${dt} ms`);
  console.log('RESULT:', JSON.stringify({
    kind: res?.kind,
    title: res?.title,
    ext: res?.ext,
    total_bytes: res?.total_bytes,
    platform: res?.platform,
    has_stream_url: !!res?.stream_url,
    stream_host: res?.stream_url ? new URL(res.stream_url).hostname : null,
    has_thumbnail: !!res?.thumbnail,
  }, null, 2));
} catch (e) {
  const dt = (performance.now() - t0).toFixed(1);
  console.log(`NOTE: live resolve ended after ${dt} ms -> ${e?.name}: ${e?.message}`);
}
