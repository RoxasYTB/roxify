# roxify

> I don't even know why I'm writing this readme. Nobody reads it, nobody cares, they'll ask an AI to summarize it anyway. I wont bother to detail my project, because it will be used by 3 people. Use an AI to analyse the code, since the users don't want to get technical détails.

## Benchmark

| | Size | Time | Throughput |
|---|---|---|---|
| ZIP | 1.9 GB | 1m59s | 29 MiB/s |
| **rox encode** | **1.3 GB** | **0m55s** | **62 MiB/s** |

Machine: ~10 year old PC (i7-6700K / 8 cores), 3.3 GB source code on ext4.

## CLI

```bash
npx rox encode <input> [output.png]
npx rox decode <input.png> [output]
```

For a higher compression ratio, opt into the slower profile:

```bash
npx rox encode <input> [output.png] --max-compression
npx rox encode <input> [output.png] --max-compression --level 9
```

The default fast profile keeps its adaptive level caps. `--max-compression` uses
level 19 by default and honors `--level 1` through `--level 22` without those caps.
It can take substantially longer and use more RAM; a higher level does not
guarantee a smaller result for every input. The archive format and decoder stay
compatible. Level 9 is an alternative when level 19 takes too long.

## Node.js

```typescript
import { encodeBinaryToPng, decodePngToBinary } from 'roxify';

const png = await encodeBinaryToPng(buf, { name: 'file.bin' });
const { buf: decoded, meta } = await decodePngToBinary(png);

const smaller = await encodeBinaryToPng(buf, {
  name: 'file.bin',
  maxCompression: true,
  compressionLevel: 9, // Omit for level 19; valid levels are 1-22.
});
```

The size-focused Node API requires the matching native module. An older native
module produces an explicit update/rebuild error instead of silently using the
fast profile.

## Build

```bash
npm install
npm run build:native
npm run build
```

## Verify

Validate an archive (decrypt, decompress and structural checks) without
extracting anything; prints a one-line JSON report and exits non-zero on
failure:

```bash
npx rox verify <input.png>
ROX_PASS='…' npx rox verify <input.png> --passphrase-env ROX_PASS
```

`--passphrase-env VAR` (encode/decode/verify) reads the passphrase from an
environment variable so it stays out of shell history and `argv`.

## Safety limits

Archives are treated as untrusted input. Extraction rejects path traversal,
duplicate/colliding entries, symlinks/hardlinks/devices in tar payloads, and
refuses to write through pre-planted symlinks. In-memory decompression and
total extracted size are capped; raise the caps for trusted huge archives:

| Variable | Default | Meaning |
|---|---|---|
| `ROX_MAX_DECOMPRESSED_MB` | 8192 | In-memory decompression ceiling (0 = unlimited) |
| `ROX_MAX_EXTRACT_MB` | 65536 | Total extracted bytes ceiling (0 = unlimited) |
| `ROX_MAX_ENTRIES` | 10000000 | Archive entry count ceiling (0 = unlimited) |
| `ROX_MAX_IMAGE_MB` | 16384 | PNG decode allocation ceiling |
| `ROX_MAX_IMAGE_DIMENSION` | 1000000 | PNG width/height ceiling |
| `ROXIFY_REQUIRE_CHECKSUM` | unset | `1` = refuse prebuilt binaries without a published `.sha256` |
| `ROXIFY_BINARY_VERSION` | package version | Explicit prebuilt-binary version override |

Prebuilt binaries downloaded by `postinstall` are pinned to the package
version (never silently upgraded to the latest release) and verified against
the release's `.sha256` asset when one is published.
