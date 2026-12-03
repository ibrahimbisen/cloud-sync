import * as Y from 'yjs';
import { Editor } from '@tiptap/core';
import StarterKit from '@tiptap/starter-kit';
import Collaboration from '@tiptap/extension-collaboration';
import { yUndoPluginKey } from 'y-prosemirror';
import Underline from '@tiptap/extension-underline';
import Link from '@tiptap/extension-link';
import Image from '@tiptap/extension-image';
import Table from '@tiptap/extension-table';
import TableRow from '@tiptap/extension-table-row';
import TableHeader from '@tiptap/extension-table-header';
import TableCell from '@tiptap/extension-table-cell';
import TextAlign from '@tiptap/extension-text-align';
import Highlight from '@tiptap/extension-highlight';
import TextStyle from '@tiptap/extension-text-style';
import Color from '@tiptap/extension-color';
import Placeholder from '@tiptap/extension-placeholder';
import { encodeFile, decodeFile } from './core.js';

const SAFE_PROTOCOLS = new Set(['http:', 'https:', 'mailto:']);

function isSafeUrl(url) {
  try {
    return SAFE_PROTOCOLS.has(new URL(String(url).trim()).protocol);
  } catch {
    return false;
  }
}

function post(msg) {
  const h = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.live;
  if (h) h.postMessage(msg);
  else console.log('[live →swift]', msg.type, msg);
}

// ---------- DOM scaffolding (static markup only; never file content) ----------

const ICONS = {
  ul: '<svg viewBox="0 0 20 20"><circle cx="4" cy="5" r="1.6"/><circle cx="4" cy="10" r="1.6"/><circle cx="4" cy="15" r="1.6"/><path d="M8 5h9M8 10h9M8 15h9"/></svg>',
  ol: '<svg viewBox="0 0 20 20"><text x="1.5" y="7" font-size="5.5" font-weight="700">1</text><text x="1.5" y="12.5" font-size="5.5" font-weight="700">2</text><text x="1.5" y="18" font-size="5.5" font-weight="700">3</text><path d="M8 5h9M8 10h9M8 15h9"/></svg>',
  quote: '<svg viewBox="0 0 20 20"><path d="M4 4v12M8 6h8M8 10h8M8 14h5"/></svg>',
  code: '<svg viewBox="0 0 20 20"><path d="M7 5l-5 5 5 5M13 5l5 5-5 5"/></svg>',
  link: '<svg viewBox="0 0 20 20"><path d="M8.5 11.5a3.5 3.5 0 0 0 5 0l2.5-2.5a3.5 3.5 0 0 0-5-5l-1 1M11.5 8.5a3.5 3.5 0 0 0-5 0L4 11a3.5 3.5 0 0 0 5 5l1-1"/></svg>',
  left: '<svg viewBox="0 0 20 20"><path d="M3 5h14M3 9h9M3 13h14M3 17h9"/></svg>',
  center: '<svg viewBox="0 0 20 20"><path d="M3 5h14M5.5 9h9M3 13h14M5.5 17h9"/></svg>',
  right: '<svg viewBox="0 0 20 20"><path d="M3 5h14M8 9h9M3 13h14M8 17h9"/></svg>',
  mark: '<svg viewBox="0 0 20 20"><path d="M12.5 3.5l4 4-7 7H5.5v-4z"/><path d="M3 18h14"/></svg>',
  table: '<svg viewBox="0 0 20 20"><rect x="2.5" y="3.5" width="15" height="13" rx="1.5"/><path d="M2.5 8h15M2.5 12.3h15M7.5 3.5v13M12.5 3.5v13"/></svg>',
  undo: '<svg viewBox="0 0 20 20"><path d="M7 4L3 8l4 4"/><path d="M3 8h9a5 5 0 0 1 0 10H8"/></svg>',
  redo: '<svg viewBox="0 0 20 20"><path d="M13 4l4 4-4 4"/><path d="M17 8H8a5 5 0 0 0 0 10h4"/></svg>',
};

const TOOLS = [
  { id: 'undo', icon: ICONS.undo, tip: 'Undo  ⌘Z', run: c => c.undo() },
  { id: 'redo', icon: ICONS.redo, tip: 'Redo  ⇧⌘Z', run: c => c.redo() },
  '|',
  { id: 'h1', label: 'H1', tip: 'Heading 1', run: c => c.toggleHeading({ level: 1 }), active: e => e.isActive('heading', { level: 1 }) },
  { id: 'h2', label: 'H2', tip: 'Heading 2', run: c => c.toggleHeading({ level: 2 }), active: e => e.isActive('heading', { level: 2 }) },
  { id: 'h3', label: 'H3', tip: 'Heading 3', run: c => c.toggleHeading({ level: 3 }), active: e => e.isActive('heading', { level: 3 }) },
  '|',
  { id: 'bold', label: 'B', cls: 't-b', tip: 'Bold  ⌘B', run: c => c.toggleBold(), active: e => e.isActive('bold') },
  { id: 'italic', label: 'I', cls: 't-i', tip: 'Italic  ⌘I', run: c => c.toggleItalic(), active: e => e.isActive('italic') },
  { id: 'underline', label: 'U', cls: 't-u', tip: 'Underline  ⌘U', run: c => c.toggleUnderline(), active: e => e.isActive('underline') },
  { id: 'strike', label: 'S', cls: 't-s', tip: 'Strikethrough  ⇧⌘S', run: c => c.toggleStrike(), active: e => e.isActive('strike') },
  { id: 'highlight', icon: ICONS.mark, tip: 'Highlight  ⇧⌘H', run: c => c.toggleHighlight(), active: e => e.isActive('highlight') },
  { id: 'link', icon: ICONS.link, tip: 'Link  ⌘K', run: null, active: e => e.isActive('link') },
  '|',
  { id: 'ul', icon: ICONS.ul, tip: 'Bulleted list', run: c => c.toggleBulletList(), active: e => e.isActive('bulletList') },
  { id: 'ol', icon: ICONS.ol, tip: 'Numbered list', run: c => c.toggleOrderedList(), active: e => e.isActive('orderedList') },
  { id: 'quote', icon: ICONS.quote, tip: 'Quote', run: c => c.toggleBlockquote(), active: e => e.isActive('blockquote') },
  { id: 'code', icon: ICONS.code, tip: 'Code block', run: c => c.toggleCodeBlock(), active: e => e.isActive('codeBlock') },
  '|',
  { id: 'left', icon: ICONS.left, tip: 'Align left', run: c => c.setTextAlign('left'), active: e => e.isActive({ textAlign: 'left' }) },
  { id: 'center', icon: ICONS.center, tip: 'Align center', run: c => c.setTextAlign('center'), active: e => e.isActive({ textAlign: 'center' }) },
  { id: 'right', icon: ICONS.right, tip: 'Align right', run: c => c.setTextAlign('right'), active: e => e.isActive({ textAlign: 'right' }) },
  '|',
  { id: 'table', icon: ICONS.table, tip: 'Insert table', run: c => c.insertTable({ rows: 3, cols: 3, withHeaderRow: true }) },
];

const ui = {};

function buildShell() {
  document.body.innerHTML =
    '<header class="bar"><div class="tools" role="toolbar" aria-label="Formatting"></div>' +
    '<form class="linkbox" hidden><input type="url" placeholder="https://…" spellcheck="false" autocomplete="off">' +
    '<button type="submit" class="lb-ok">Apply</button><button type="button" class="lb-rm">Remove</button>' +
    '<button type="button" class="lb-x" aria-label="Cancel">✕</button></form>' +
    '<div class="status" aria-live="polite"><span class="dot"></span><span class="txt"></span></div></header>' +
    '<main class="desk"><article class="page"></article></main>';
  ui.tools = document.querySelector('.tools');
  ui.page = document.querySelector('.page');
  ui.status = document.querySelector('.status .txt');
  ui.statusBox = document.querySelector('.status');
  ui.linkbox = document.querySelector('.linkbox');
  ui.linkInput = ui.linkbox.querySelector('input');
  ui.buttons = [];

  for (const t of TOOLS) {
    if (t === '|') {
      const s = document.createElement('span');
      s.className = 'sep';
      ui.tools.appendChild(s);
      continue;
    }
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'tb' + (t.cls ? ' ' + t.cls : '');
    b.title = t.tip;
    b.setAttribute('aria-label', t.tip);
    if (t.icon) b.innerHTML = t.icon; else b.textContent = t.label;
    b.addEventListener('mousedown', e => e.preventDefault()); // keep editor selection
    b.addEventListener('click', () => {
      if (!editor || !editor.isEditable) return;
      if (t.id === 'link') return openLinkBox();
      t.run(editor.chain().focus()).run();
    });
    ui.tools.appendChild(b);
    ui.buttons.push({ t, b });
  }

  ui.linkbox.addEventListener('submit', e => {
    e.preventDefault();
    applyLink(ui.linkInput.value);
  });
  ui.linkbox.querySelector('.lb-rm').addEventListener('click', () => {
    editor && editor.chain().focus().extendMarkRange('link').unsetLink().run();
    closeLinkBox();
  });
  ui.linkbox.querySelector('.lb-x').addEventListener('click', () => closeLinkBox(true));
  ui.linkInput.addEventListener('keydown', e => {
    if (e.key === 'Escape') { e.preventDefault(); closeLinkBox(true); }
  });
}

function refreshToolbar() {
  if (!editor) return;
  for (const { t, b } of ui.buttons) {
    b.classList.toggle('on', !!(t.active && t.active(editor)));
    if (t.id === 'undo') b.disabled = !editor.can().undo();
    if (t.id === 'redo') b.disabled = !editor.can().redo();
  }
}

function openLinkBox() {
  const href = editor.getAttributes('link').href || '';
  ui.linkInput.value = href;
  ui.linkbox.querySelector('.lb-rm').hidden = !href;
  ui.linkbox.hidden = false;
  ui.linkInput.classList.remove('bad');
  ui.linkInput.focus();
  ui.linkInput.select();
}

function closeLinkBox(refocus) {
  ui.linkbox.hidden = true;
  if (refocus && editor) editor.commands.focus();
}

function applyLink(raw) {
  let url = String(raw || '').trim();
  if (!url) {
    editor.chain().focus().extendMarkRange('link').unsetLink().run();
    return closeLinkBox();
  }
  if (!/^[a-z][a-z0-9+.-]*:/i.test(url)) url = (url.includes('@') && !url.includes('/') ? 'mailto:' : 'https://') + url;
  if (!isSafeUrl(url)) {
    ui.linkInput.classList.add('bad');
    return;
  }
  const chain = editor.chain().focus().extendMarkRange('link');
  if (editor.state.selection.empty && !editor.isActive('link')) {
    chain.insertContent({ type: 'text', text: url, marks: [{ type: 'link', attrs: { href: url } }] }).run();
  } else {
    chain.setLink({ href: url }).run();
  }
  closeLinkBox();
}

// ---------- editor lifecycle ----------

let editor = null;
let ydoc = null;
let title = 'Untitled';
let saveTimer = null;
let muted = true; // swallow ydoc updates caused by load/conversion

function scheduleSave() {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(() => {
    saveTimer = null;
    try { post({ type: 'save', text: live.serialize() }); }
    catch (e) { post({ type: 'error', message: 'serialize failed: ' + (e && e.message || e) }); }
  }, 300);
}

function teardown() {
  clearTimeout(saveTimer);
  saveTimer = null;
  closeLinkBox();
  if (editor) editor.destroy();
  if (ydoc) ydoc.destroy();
  editor = null;
  ydoc = null;
  ui.page.textContent = '';
}

function createEditor(doc, editable) {
  return new Editor({
    element: ui.page,
    editable,
    extensions: [
      StarterKit.configure({ history: false }), // Collaboration provides yjs undo/redo
      Collaboration.configure({ document: doc, field: 'default' }),
      Underline,
      Link.configure({
        openOnClick: false,
        autolink: true,
        linkOnPaste: true,
        protocols: [],
        defaultProtocol: 'https',
        isAllowedUri: url => isSafeUrl(url),
        shouldAutoLink: url => isSafeUrl(url), // bare domains (example.com) are not autolinked
        HTMLAttributes: { rel: 'noopener noreferrer nofollow', target: null },
      }),
      Image.configure({ allowBase64: true }),
      Table.configure({ resizable: false }),
      TableRow,
      TableHeader,
      TableCell,
      TextAlign.configure({ types: ['heading', 'paragraph'] }),
      Highlight,
      TextStyle,
      Color,
      Placeholder.configure({ placeholder: 'Start writing…' }),
    ],
    editorProps: { attributes: { class: 'prose', spellcheck: 'true' } },
    onTransaction: refreshToolbar,
    onSelectionUpdate: refreshToolbar,
  });
}

const live = {
  load(text, editable, fallbackTitle) {
    muted = true;
    try {
      teardown();
      const file = decodeFile(text);
      title = file.title || (fallbackTitle ? String(fallbackTitle) : '') || 'Untitled';
      editable = !!editable;
      document.documentElement.classList.toggle('readonly', !editable);

      ydoc = new Y.Doc();
      if (file.state) Y.applyUpdate(ydoc, file.state); // before the editor binds
      ydoc.on('update', (_u, origin) => {
        if (muted || origin === 'remote' || !editor || !editor.isEditable) return;
        scheduleSave();
      });

      editor = createEditor(ydoc, editable);
      if (!file.state && file.html) {
        // Conversion: Tiptap parses with an inert DOMParser and drops anything outside the schema.
        editor.commands.setContent(file.html, false);
        // The import must not be undoable, or one ⌘Z would blank the document.
        const um = yUndoPluginKey.getState(editor.state)?.undoManager;
        if (um) um.clear();
      }
      refreshToolbar();
      document.title = title;
    } catch (e) {
      post({ type: 'error', message: 'load failed: ' + (e && e.message || e) });
    } finally {
      // y-prosemirror finishes its first render on a timer; unmute after it.
      setTimeout(() => { muted = false; }, 0);
    }
  },

  remote(text) {
    try {
      if (!ydoc) return;
      const { state } = decodeFile(text);
      if (!state) return;
      Y.applyUpdate(ydoc, state, 'remote');
    } catch (e) {
      post({ type: 'error', message: 'remote merge failed: ' + (e && e.message || e) });
    }
  },

  serialize() {
    if (!editor || !ydoc) throw new Error('no document loaded');
    return encodeFile({ title, html: editor.getHTML(), state: Y.encodeStateAsUpdate(ydoc) });
  },

  setStatus(text) {
    const s = String(text == null ? '' : text);
    ui.status.textContent = s;
    ui.statusBox.dataset.tone =
      /offline|error|fail|conflict/i.test(s) ? 'warn' :
      /read.?only/i.test(s) ? 'ro' :
      /sav(ing|e…)|sync/i.test(s) ? 'busy' : 'ok';
    ui.statusBox.hidden = !s;
  },
};

function boot() {
  buildShell();
  live.setStatus('');
  document.addEventListener('keydown', e => {
    if (editor && editor.isEditable && (e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      openLinkBox();
    }
  });
  window.live = live;
  post({ type: 'ready' });
}

if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', boot);
else boot();
