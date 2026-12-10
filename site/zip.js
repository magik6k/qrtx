// Just enough zip to save several received files at once: no compression, and
// the contents stay in their Blobs instead of being copied.

const TABLE = Uint32Array.from({ length: 256 }, (_, n) => {
  for (let k = 0; k < 8; k++) n = n & 1 ? 0xedb88320 ^ (n >>> 1) : n >>> 1;
  return n;
});

/** CRC-32 of `bytes`, continuing from an earlier chunk's result. */
export function crc32(bytes, crc = 0) {
  crc = ~crc;
  for (let i = 0; i < bytes.length; i++) crc = TABLE[(crc ^ bytes[i]) & 0xff] ^ (crc >>> 8);
  return ~crc >>> 0;
}

// classic zip has 32-bit sizes and offsets and 16-bit counts
export const zipFits = (files) =>
  files.length < 0xffff && files.reduce((n, f) => n + f.file.size + 2 * f.path.length * 3 + 100, 0) < 0xffffffff;

/** `files`: [{path, file: Blob, crc}] */
export function zip(files) {
  const now = new Date();
  const time = (now.getHours() << 11) | (now.getMinutes() << 5) | (now.getSeconds() >> 1);
  const date = ((now.getFullYear() - 1980) << 9) | ((now.getMonth() + 1) << 5) | now.getDate();
  const parts = [], directory = [];
  let offset = 0;
  const record = (signature, fields) => {
    const view = new DataView(new ArrayBuffer(4 + fields.reduce((n, [size]) => n + size, 0)));
    view.setUint32(0, signature, true);
    let at = 4;
    for (const [size, value] of fields) {
      size === 2 ? view.setUint16(at, value, true) : view.setUint32(at, value, true);
      at += size;
    }
    return new Uint8Array(view.buffer);
  };
  for (const { path, file, crc } of files) {
    const name = new TextEncoder().encode(path);
    // version, flags (UTF-8 names), method (stored), time, date, crc, sizes, name and extra lengths
    const common = [[2, 20], [2, 0x0800], [2, 0], [2, time], [2, date], [4, crc], [4, file.size], [4, file.size], [2, name.length], [2, 0]];
    const local = record(0x04034b50, common);
    parts.push(local, name, file);
    // made by, the above, comment length, disk, attributes (internal, external), offset
    directory.push(record(0x02014b50, [[2, 20], ...common, [2, 0], [2, 0], [2, 0], [4, 0], [4, offset]]), name);
    offset += local.length + name.length + file.size;
  }
  const size = directory.reduce((n, d) => n + d.length, 0);
  const end = record(0x06054b50, [[2, 0], [2, 0], [2, files.length], [2, files.length], [4, size], [4, offset], [2, 0]]);
  return new Blob([...parts, ...directory, end], { type: "application/zip" });
}
