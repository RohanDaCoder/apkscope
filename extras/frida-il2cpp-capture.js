// apkscope il2cpp capture — save libil2cpp.so's memory ranges and the decrypted
// global-metadata.dat of a running Unity game, before (and after) il2cpp_init touches them.
//
// Usage (spawn, the usual case):
//   frida -U -f <package> -l extras/frida-il2cpp-capture.js --no-pause
// Attach instead (already running, decryption already happened):
//   frida -U -n <process name> -l extras/frida-il2cpp-capture.js
//
// Output goes to OUT (default /data/local/tmp/apkscope-capture, needs a root
// frida-server; change OUT if you attach to an app you can write as). Pull it with
//   adb pull /data/local/tmp/apkscope-capture
// and read it with
//   apkscope il2cpp --so <that dir> --metadata <that dir>/global-metadata.dat \
//                   [--rebuild-so libil2cpp-rebuilt.so]
//
// Notes:
// - ranges are found through /proc/self/maps (Process.enumerateRanges), so this also
//   works on x86 emulators where libil2cpp runs under native-bridge ARM translation
//   and is missing from Process.enumerateModules()
// - the pristine libil2cpp image is saved at script load (before Unity code runs);
//   the metadata is scanned after il2cpp_init returns, when a protected game has
//   decrypted it — plus a timed fallback for engines without the export

const OUT = '/data/local/tmp/apkscope-capture';

function log(msg) { console.log('[apkscope] ' + msg); }

// ---- output helpers ----
function mkdirp(path) {
  const sep = path.lastIndexOf('/');
  if (sep <= 0) return;
  mkdirp(path.slice(0, sep));
  try { new File(path + '/.keep', 'w').close(); } catch (e) { /* exists */ }
}

function writeFile(name, bytes) {
  const f = new File(OUT + '/' + name, 'wb');
  f.write(bytes);
  f.close();
}

// ---- the module's ranges, from /proc/self/maps (native-bridge safe) ----
function il2cppRanges() {
  const out = [];
  for (const r of Process.enumerateRanges({ protection: 'r--', coalesce: false })) {
    const p = (r.file && r.file.path) || '';
    if (p.indexOf('libil2cpp.so') >= 0) out.push(r);
  }
  // merge adjacent ranges (r-- / r-x / rw- pieces of the same module)
  const merged = [];
  for (const r of out) {
    const last = merged[merged.length - 1];
    if (last && last.base.add(last.size).equals(r.base)) {
      last.size = last.size + r.size;
    } else {
      merged.push({ base: r.base, size: r.size });
    }
  }
  return merged;
}

function dumpRanges(tag) {
  const ranges = il2cppRanges();
  if (ranges.length === 0) {
    log('no libil2cpp.so ranges yet (' + tag + ')');
    return false;
  }
  const manifest = [];
  for (const r of ranges) {
    const start = r.base, len = r.size;
    const name = start.toString(16) + '-' + len.toString(16) + '.bin';
    try {
      writeFile(name, Memory.readByteArray(start, len.toNumber()));
      manifest.push({ base: '0x' + start.toString(16), size: len.toNumber(), file: name });
      log(tag + ': ' + name + ' (' + len.toString() + ' bytes)');
    } catch (e) {
      log(tag + ': ' + name + ' unreadable: ' + e);
    }
  }
  writeFile('ranges.json', JSON.stringify(manifest, null, 2));
  return true;
}

// ---- the decrypted metadata, found by its magic in writable memory ----
function dumpMetadata(tag) {
  const MAGIC = 'af 1b b1 fa'; // 0xFAB11BAF, little endian
  let found = 0;
  const seen = {};
  for (const r of Process.enumerateRanges({ protection: 'rw-', coalesce: false })) {
    if (r.size > 64 * 1024 * 1024) continue;
    let hits = [];
    try {
      hits = Memory.scanSync(r.base, r.size, MAGIC);
    } catch (e) { continue; }
    for (const hit of hits) {
      const at = hit.address;
      // the header: magic(4) version(4) then (offset, size) pairs; the file ends at
      // the last section's end (v24-v31: 8-byte pairs; v38+: 12-byte triples)
      const read32 = (off) => Memory.readU32(at.add(off));
      const version = read32(4);
      if (version < 16 || version > 130) continue;
      const stride = version >= 38 ? 12 : 8;
      let end = 8 + 31 * stride;
      for (let i = 0; i < 31; i++) {
        const o = read32(8 + i * stride);
        const sz = read32(8 + i * stride + 4);
        if (o < 0x10000 && sz < 0x8000000 && o + sz > end) end = o + sz;
      }
      const key = at.toString();
      if (seen[key]) continue;
      seen[key] = true;
      const name = 'global-metadata-' + found + '.dat';
      try {
        writeFile(name, Memory.readByteArray(at, end));
        log(tag + ': ' + name + ' at ' + key + ' (metadata v' + version + ', ' + end + ' bytes)');
        found++;
      } catch (e) {
        log(tag + ': metadata at ' + key + ' unreadable: ' + e);
      }
    }
  }
  if (found === 0) log(tag + ': no decrypted metadata found (not initialized yet?)');
  return found;
}

// ---- run ----
mkdirp(OUT);
const phase0 = dumpRanges('spawn');
let dumpedAfterInit = false;
function afterInit() {
  if (dumpedAfterInit) return;
  dumpedAfterInit = true;
  dumpRanges('after-init');
  dumpMetadata('after-init');
}

try {
  const init = Module.getExportByName(null, 'il2cpp_init');
  Interceptor.attach(init, { onLeave: afterInit });
  log('hooked il2cpp_init; waiting for the game to decrypt its metadata');
} catch (e) {
  log('il2cpp_init not exported; falling back to a timed capture');
}
// fallbacks: engines without the export, or an init that already ran (attach)
setTimeout(afterInit, 15000);
setTimeout(function () { dumpMetadata('late'); }, 30000);

if (!phase0) {
  // spawned too early to see the module: retry as it appears
  const t = setInterval(function () {
    if (dumpRanges('spawn-retry')) clearInterval(t);
  }, 500);
  setTimeout(function () { clearInterval(t); }, 30000);
}
