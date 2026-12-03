import { test } from 'node:test';
import assert from 'node:assert/strict';
import * as Y from 'yjs';
import { encodeFile, decodeFile } from '../src/core.js';

function para(text) {
  const p = new Y.XmlElement('paragraph');
  p.insert(0, [new Y.XmlText(text)]);
  return p;
}

function fileFromDoc(doc, title) {
  return encodeFile({ title, html: '<p>snapshot</p>', state: Y.encodeStateAsUpdate(doc) });
}

function docFromFile(text) {
  const { state } = decodeFile(text);
  const doc = new Y.Doc();
  Y.applyUpdate(doc, state);
  return doc;
}

test('two clients editing concurrently merge both edits', () => {
  const seed = new Y.Doc();
  seed.getXmlFragment('default').insert(0, [para('base')]);
  const original = fileFromDoc(seed, 'Shared');

  const a = docFromFile(original);
  const b = docFromFile(original);
  a.getXmlFragment('default').insert(1, [para('from A')]);
  b.getXmlFragment('default').insert(0, [para('from B')]);

  const savedByA = fileFromDoc(a, 'Shared');

  // B receives A's file, merges it, saves.
  Y.applyUpdate(b, decodeFile(savedByA).state, 'remote');
  const savedByB = fileFromDoc(b, 'Shared');

  const final = docFromFile(savedByB).getXmlFragment('default').toString();
  assert.match(final, /from A/);
  assert.match(final, /from B/);
  assert.match(final, /base/);

  // A merging B's result converges to the same content.
  Y.applyUpdate(a, decodeFile(savedByB).state, 'remote');
  assert.equal(a.getXmlFragment('default').toString(), final);
});

test('encode/decode round-trips title, html, state', () => {
  const doc = new Y.Doc();
  doc.getXmlFragment('default').insert(0, [para('hello & <world>')]);
  const state = Y.encodeStateAsUpdate(doc);
  const x = { title: 'Plan "Q4" & more — ünïcode', html: '<h1>Hi</h1><p>a &amp; b &lt;c&gt;</p>', state };
  const out = decodeFile(encodeFile(x));
  assert.equal(out.title, x.title);
  assert.equal(out.html, x.html);
  assert.deepEqual(out.state, state);
});

test('plain HTML decodes with state null', () => {
  const out = decodeFile('<html><head><title>Old</title></head><body><p>Plain</p></body></html>');
  assert.equal(out.state, null);
  assert.equal(out.title, 'Old');
  assert.equal(out.html, '<p>Plain</p>');
  const frag = decodeFile('<p>Just a fragment</p>');
  assert.equal(frag.state, null);
  assert.equal(frag.html, '<p>Just a fragment</p>');
});

test('malicious title is escaped', () => {
  const evil = 'x</title><script>alert(1)</script>';
  const text = encodeFile({ title: evil, html: '<p>a</p>', state: new Uint8Array([1, 2, 3]) });
  assert.ok(!text.includes('</title><script>alert'));
  assert.ok(text.includes('<title>x&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt;</title>'));
  assert.equal(decodeFile(text).title, evil);
  assert.equal((text.match(/<script/g) || []).length, 1);
});
