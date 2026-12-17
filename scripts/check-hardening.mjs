#!/usr/bin/env node
// Regression tests for the hardening PR: malformed archives must fail
// cleanly (never throw uncaught / loop / silently corrupt), and the
// postinstall downloader must stay pinned + checksum-aware.
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, symlinkSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { packPaths, unpackBuffer } = await import('../dist/pack.js');
const { parallelZstdDecompress } = await import('../dist/utils/zstd.js');

// --- unpackBuffer: malformed ROXI / ROXP return null, never throw ---
{
  const badIndex = Buffer.alloc(8);
  badIndex.writeUInt32BE(0x524f5849, 0);
  badIndex.writeUInt32BE(0xffffff00, 4); // index longer than buffer
  assert.equal(unpackBuffer(badIndex), null);

  const notJson = Buffer.concat([
    (() => { const h = Buffer.alloc(8); h.writeUInt32BE(0x524f5849, 0); h.writeUInt32BE(4, 4); return h; })(),
    Buffer.from('nope'),
  ]);
  assert.equal(unpackBuffer(notJson), null);

  const negativeOffset = (() => {
    const index = Buffer.from(JSON.stringify([{ path: 'a.txt', blockId: 0, offset: -5, size: 3 }]));
    const h = Buffer.alloc(8);
    h.writeUInt32BE(0x524f5849, 0);
    h.writeUInt32BE(index.length, 4);
    return Buffer.concat([h, index, Buffer.alloc(32)]);
  })();
  assert.equal(unpackBuffer(negativeOffset), null);

  // ROXP entry claiming more content than the buffer holds.
  const truncated = Buffer.alloc(8 + 2 + 5 + 8 + 2);
  truncated.writeUInt32BE(0x524f5850, 0);
  truncated.writeUInt32BE(1, 4);
  truncated.writeUInt16BE(5, 8);
  truncated.write('a.txt', 10);
  truncated.writeBigUInt64BE(1n << 40n, 15);
  assert.equal(unpackBuffer(truncated), null);
  console.log('PASS unpackBuffer rejects malformed ROXI/ROXP');
}

// --- packPaths: deterministic, rejects escapes and symlink cycles ---
{
  const dir = mkdtempSync(join(tmpdir(), 'rox-hardening-'));
  try {
    mkdirSync(join(dir, 'sub'));
    writeFileSync(join(dir, 'b.txt'), 'b');
    writeFileSync(join(dir, 'a.txt'), 'a');
    writeFileSync(join(dir, 'sub', 'c.txt'), 'c');
    const first = packPaths([dir], dir);
    const second = packPaths([dir], dir);
    assert.deepEqual(first.list, ['a.txt', 'b.txt', 'sub/c.txt']);
    assert.ok(first.buf.equals(second.buf), 'packing must be deterministic');
    const roundtrip = unpackBuffer(first.buf);
    assert.deepEqual(roundtrip.files.map((f) => f.path), first.list);

    // A file outside the base directory must be refused, not packed as ../
    assert.throws(() => packPaths([join(dir, 'a.txt')], join(dir, 'sub')), /outside the base/);

    // Directory symlink cycle must error instead of recursing forever.
    try {
      symlinkSync(dir, join(dir, 'sub', 'loop'), 'dir');
      assert.throws(() => packPaths([dir], dir), /cycle/);
    } catch (e) {
      if (e.code !== 'EPERM' && e.code !== 'EACCES') throw e;
      console.log('SKIP symlink cycle (cannot create symlink here)');
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  console.log('PASS packPaths deterministic + escape/cycle rejection');
}

// --- parallelZstdDecompress: forged chunk headers rejected up front ---
{
  const hugeCount = Buffer.alloc(16);
  hugeCount.writeUInt32BE(0x5a535444, 0); // ZSTD chunk container magic
  hugeCount.writeUInt32BE(0xffffffff, 4);
  await assert.rejects(parallelZstdDecompress(hugeCount), /Invalid zstd chunk count/);

  const truncatedChunk = Buffer.alloc(8 + 4 + 2);
  truncatedChunk.writeUInt32BE(0x5a535444, 0);
  truncatedChunk.writeUInt32BE(1, 4);
  truncatedChunk.writeUInt32BE(1000, 8); // declares 1000 bytes, provides 2
  await assert.rejects(parallelZstdDecompress(truncatedChunk), /Truncated zstd chunk/);
  console.log('PASS parallelZstdDecompress validates chunk headers');
}

// --- download-binary: pinned version, checksum parsing, redirect allowlist ---
{
  const { _internals } = require('./download-binary.cjs');
  const pkgVersion = require('../package.json').version;
  assert.equal(_internals.resolveVersion({}), pkgVersion);
  assert.equal(_internals.resolveVersion({ ROXIFY_BINARY_VERSION: 'v1.2.3' }), '1.2.3');
  assert.throws(() => _internals.resolveVersion({ ROXIFY_BINARY_VERSION: '../../etc' }), /Invalid/);

  const digest = 'a'.repeat(64);
  assert.equal(_internals.parseChecksum(`${digest}  roxify_native-x`), digest);
  assert.equal(_internals.parseChecksum('not a checksum'), null);

  assert.ok(_internals.isAllowedDownloadUrl('https://github.com/RoxasYTB/roxify/releases/download/v1/x'));
  assert.ok(_internals.isAllowedDownloadUrl('https://objects.githubusercontent.com/x'));
  assert.ok(!_internals.isAllowedDownloadUrl('http://github.com/x'));
  assert.ok(!_internals.isAllowedDownloadUrl('https://github.com.evil.example/x'));
  assert.ok(!_internals.isAllowedDownloadUrl('https://evil.example/x'));
  console.log('PASS download-binary pinning/checksum/allowlist');
}

console.log('All hardening checks passed');
