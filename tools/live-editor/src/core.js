// Pure .live file encode/decode. No DOM, no Buffer: runs in WKWebView and Node.

const STATE_RE = /<script\b[^>]*\bid\s*=\s*["']cloudsync-live-state["'][^>]*>([\s\S]*?)<\/script\s*>/gi;
const BODY_RE = /<body\b[^>]*>([\s\S]*)<\/body\s*>/i;
const BODY_OPEN_RE = /<body\b[^>]*>([\s\S]*)$/i;
const TITLE_RE = /<title\b[^>]*>([\s\S]*?)<\/title\s*>/i;

export function escapeTitle(s) {
  return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

export function unescapeEntities(s) {
  return s.replace(/&(#x[0-9a-f]+|#\d+|amp|lt|gt|quot|apos|#39|nbsp);/gi, (m, e) => {
    const k = e.toLowerCase();
    if (k === 'amp') return '&';
    if (k === 'lt') return '<';
    if (k === 'gt') return '>';
    if (k === 'quot') return '"';
    if (k === 'apos') return "'";
    if (k === 'nbsp') return ' ';
    const code = k[1] === 'x' ? parseInt(k.slice(2), 16) : parseInt(k.slice(1), 10);
    try { return String.fromCodePoint(code); } catch { return m; }
  });
}

export function bytesToBase64(bytes) {
  let bin = '';
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    bin += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
  }
  return btoa(bin);
}

export function base64ToBytes(b64) {
  const bin = atob(b64.replace(/\s+/g, ''));
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export function encodeFile({ title, html, state }) {
  return '<!DOCTYPE html>\n' +
    '<html><head><meta charset="utf-8"><meta name="generator" content="CloudSync Live 1">' +
    '<title>' + escapeTitle(title || '') + '</title></head>\n' +
    '<body>\n' +
    (html || '') + '\n' +
    '<script type="application/x-cloudsync-live" id="cloudsync-live-state">' + bytesToBase64(state) + '</script>\n' +
    '</body></html>\n';
}

export function decodeFile(text) {
  text = String(text || '');
  let state = null;
  let m;
  STATE_RE.lastIndex = 0;
  while ((m = STATE_RE.exec(text)) !== null) {
    const b64 = m[1].trim();
    if (b64) state = base64ToBytes(b64); // last state script wins
  }
  const tm = TITLE_RE.exec(text);
  const title = tm ? unescapeEntities(tm[1]).trim() : '';
  const bm = BODY_RE.exec(text) || BODY_OPEN_RE.exec(text);
  let html = bm ? bm[1] : text;
  html = html.replace(STATE_RE, '').trim();
  return { title, html, state };
}
