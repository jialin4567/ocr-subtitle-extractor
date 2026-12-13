#!/usr/bin/env node
// 由源 PNG 生成 Tauri 双端打包所需的 PNG / ICO / ICNS 图标。
// 仅依赖 Node 内置模块（zlib），可在无 Pillow/ImageMagick 的环境复现。
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { deflateSync, inflateSync } from "node:zlib";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const iconDir = join(root, "apps/desktop/src-tauri/icons");
const source = join(iconDir, "icon.png");

const PNG_SIG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function crc32(buf) {
  let c = 0xffffffff;
  for (const byte of buf) {
    c ^= byte;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  }
  return (c ^ 0xffffffff) >>> 0;
}

function chunk(type, data) {
  const out = Buffer.alloc(12 + data.length);
  out.writeUInt32BE(data.length, 0);
  out.write(type, 4, "ascii");
  data.copy(out, 8);
  out.writeUInt32BE(crc32(Buffer.concat([Buffer.from(type, "ascii"), data])), 8 + data.length);
  return out;
}

/** 解析非隔行 8bit RGB/RGBA PNG，返回 RGBA 像素。 */
function decodePng(buf) {
  if (!buf.subarray(0, 8).equals(PNG_SIG)) throw new Error("not a PNG");
  let offset = 8;
  let width = 0;
  let height = 0;
  let colorType = 0;
  const idat = [];
  while (offset < buf.length) {
    const len = buf.readUInt32BE(offset);
    const type = buf.subarray(offset + 4, offset + 8).toString("ascii");
    const data = buf.subarray(offset + 8, offset + 8 + len);
    if (type === "IHDR") {
      width = data.readUInt32BE(0);
      height = data.readUInt32BE(4);
      if (data[8] !== 8) throw new Error(`unsupported bit depth ${data[8]}`);
      if (data[12] !== 0) throw new Error("interlaced PNG unsupported");
      colorType = data[9];
      if (colorType !== 2 && colorType !== 6) throw new Error(`unsupported color type ${colorType}`);
    } else if (type === "IDAT") {
      idat.push(data);
    } else if (type === "IEND") {
      break;
    }
    offset += 12 + len;
  }
  const bpp = colorType === 6 ? 4 : 3;
  const stride = width * bpp;
  const raw = inflateSync(Buffer.concat(idat));
  const out = new Uint8Array(width * height * 4);
  const prev = new Uint8Array(stride);
  const line = new Uint8Array(stride);
  for (let y = 0; y < height; y++) {
    const filter = raw[y * (stride + 1)];
    const src = raw.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1));
    for (let i = 0; i < stride; i++) {
      const a = i >= bpp ? line[i - bpp] : 0;
      const b = prev[i];
      const c = i >= bpp ? prev[i - bpp] : 0;
      let value = src[i];
      if (filter === 1) value += a;
      else if (filter === 2) value += b;
      else if (filter === 3) value += (a + b) >> 1;
      else if (filter === 4) {
        const p = a + b - c;
        const pa = Math.abs(p - a);
        const pb = Math.abs(p - b);
        const pc = Math.abs(p - c);
        value += pa <= pb && pa <= pc ? a : pb <= pc ? b : c;
      }
      line[i] = value & 0xff;
    }
    for (let x = 0; x < width; x++) {
      const s = x * bpp;
      const d = (y * width + x) * 4;
      out[d] = line[s];
      out[d + 1] = line[s + 1];
      out[d + 2] = line[s + 2];
      out[d + 3] = bpp === 4 ? line[s + 3] : 255;
    }
    prev.set(line);
  }
  return { width, height, rgba: out };
}

/**
 * 双线性缩放（alpha 预乘），避免 nearest 在小尺寸下产生锯齿。
 *
 * 预览/打包图标来自 1024px 高清源图，16~256px 必须保持圆角与细线平滑；
 * 预乘 alpha 可防止透明边缘出现黑边。
 */
function resizeImage(img, size) {
  const out = new Uint8Array(size * size * 4);
  const scaleX = img.width / size;
  const scaleY = img.height / size;
  const sample = (x, y) => {
    const cx = Math.min(img.width - 1, Math.max(0, x));
    const cy = Math.min(img.height - 1, Math.max(0, y));
    const i = (cy * img.width + cx) * 4;
    return [img.rgba[i], img.rgba[i + 1], img.rgba[i + 2], img.rgba[i + 3]];
  };
  for (let y = 0; y < size; y++) {
    const fy = (y + 0.5) * scaleY - 0.5;
    const y0 = Math.floor(fy);
    const wy = fy - y0;
    for (let x = 0; x < size; x++) {
      const fx = (x + 0.5) * scaleX - 0.5;
      const x0 = Math.floor(fx);
      const wx = fx - x0;
      const p00 = sample(x0, y0);
      const p10 = sample(x0 + 1, y0);
      const p01 = sample(x0, y0 + 1);
      const p11 = sample(x0 + 1, y0 + 1);
      const w00 = (1 - wx) * (1 - wy);
      const w10 = wx * (1 - wy);
      const w01 = (1 - wx) * wy;
      const w11 = wx * wy;
      const a = p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11;
      const d = (y * size + x) * 4;
      if (a <= 0) continue;
      out[d] = Math.round((p00[0] * p00[3] * w00 + p10[0] * p10[3] * w10 + p01[0] * p01[3] * w01 + p11[0] * p11[3] * w11) / a);
      out[d + 1] = Math.round((p00[1] * p00[3] * w00 + p10[1] * p10[3] * w10 + p01[1] * p01[3] * w01 + p11[1] * p11[3] * w11) / a);
      out[d + 2] = Math.round((p00[2] * p00[3] * w00 + p10[2] * p10[3] * w10 + p01[2] * p01[3] * w01 + p11[2] * p11[3] * w11) / a);
      out[d + 3] = Math.round(a);
    }
  }
  return { size, rgba: out };
}

function encodePng({ size, rgba }) {
  const stride = size * 4;
  const raw = Buffer.alloc((stride + 1) * size);
  for (let y = 0; y < size; y++) {
    raw[y * (stride + 1)] = 0;
    Buffer.from(rgba.buffer, rgba.byteOffset + y * stride, stride).copy(
      raw,
      y * (stride + 1) + 1,
    );
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0);
  ihdr.writeUInt32BE(size, 4);
  ihdr[8] = 8;
  ihdr[9] = 6;
  return Buffer.concat([
    PNG_SIG,
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

/**
 * 生成 Windows rc.exe 可直接解析的 32bpp DIB 帧：
 * BITMAPINFOHEADER + 自下而上的 BGRA XOR 数据 + 1bpp 自下而上的 AND 掩码。
 * 小尺寸图标不能用 PNG 帧，否则部分 rc.exe 版本会报 RC2176 (old DIB)。
 */
function buildDib({ size, rgba }) {
  const headerSize = 40;
  const xorSize = size * size * 4;
  const maskStride = Math.ceil(size / 32) * 4;
  const andSize = maskStride * size;
  const out = Buffer.alloc(headerSize + xorSize + andSize);

  out.writeUInt32LE(headerSize, 0); // biSize
  out.writeInt32LE(size, 4); // biWidth
  out.writeInt32LE(size * 2, 8); // biHeight（XOR + AND 两段）
  out.writeUInt16LE(1, 12); // biPlanes
  out.writeUInt16LE(32, 14); // biBitCount
  out.writeUInt32LE(0, 16); // biCompression = BI_RGB
  out.writeUInt32LE(xorSize + andSize, 20); // biSizeImage
  out.writeInt32LE(0, 24); // biXPelsPerMeter
  out.writeInt32LE(0, 28); // biYPelsPerMeter
  out.writeUInt32LE(0, 32); // biClrUsed
  out.writeUInt32LE(0, 36); // biClrImportant

  // XOR：自下而上，BGRA。
  let p = headerSize;
  for (let y = size - 1; y >= 0; y--) {
    for (let x = 0; x < size; x++) {
      const s = (y * size + x) * 4;
      out[p++] = rgba[s + 2];
      out[p++] = rgba[s + 1];
      out[p++] = rgba[s];
      out[p++] = rgba[s + 3];
    }
  }

  // AND 掩码：alpha 为 0 的像素置 1（透明），行按 4 字节对齐并自下而上。
  const maskBase = headerSize + xorSize;
  for (let y = size - 1; y >= 0; y--) {
    const row = maskBase + (size - 1 - y) * maskStride;
    for (let x = 0; x < size; x++) {
      if (rgba[(y * size + x) * 4 + 3] === 0) out[row + (x >> 3)] |= 0x80 >> (x & 7);
    }
  }
  return out;
}

/** 校验 ICO 结构与每一帧的 DIB 头部，返回解析结果。 */
function validateIco(buf) {
  const fail = (msg) => {
    throw new Error(`invalid icon.ico: ${msg}`);
  };
  if (buf.length < 6) fail("too short");
  if (buf.readUInt16LE(0) !== 0) fail("reserved field");
  if (buf.readUInt16LE(2) !== 1) fail("type != 1");
  const count = buf.readUInt16LE(4);
  if (count === 0 || count > 64) fail(`bad image count ${count}`);
  let expectedOffset = 6 + count * 16;
  const frames = [];
  for (let i = 0; i < count; i++) {
    const o = 6 + i * 16;
    const size = buf[o] || 256;
    if ((buf[o] || 256) !== (buf[o + 1] || 256)) fail(`frame ${i} not square`);
    const planes = buf.readUInt16LE(o + 4);
    const bpp = buf.readUInt16LE(o + 6);
    const bytes = buf.readUInt32LE(o + 8);
    const offset = buf.readUInt32LE(o + 12);
    if (planes !== 1) fail(`frame ${i} planes=${planes}`);
    if (offset !== expectedOffset) fail(`frame ${i} offset ${offset} != ${expectedOffset}`);
    if (offset + bytes > buf.length) fail(`frame ${i} data out of range`);
    expectedOffset += bytes;

    const isPng = buf.subarray(offset, offset + 8).equals(PNG_SIG);
    if (isPng) {
      if (size < 256) fail(`frame ${i} (${size}px) must be DIB, not PNG`);
      frames.push({ size, kind: "png" });
      continue;
    }
    if (bpp !== 32) fail(`frame ${i} bpp=${bpp}`);
    if (bytes < 40) fail(`frame ${i} DIB too short`);
    const biSize = buf.readUInt32LE(offset);
    const biWidth = buf.readInt32LE(offset + 4);
    const biHeight = buf.readInt32LE(offset + 8);
    const biPlanes = buf.readUInt16LE(offset + 12);
    const biBitCount = buf.readUInt16LE(offset + 14);
    const biCompression = buf.readUInt32LE(offset + 16);
    const biSizeImage = buf.readUInt32LE(offset + 20);
    if (biSize !== 40) fail(`frame ${i} biSize=${biSize}`);
    if (biWidth !== size) fail(`frame ${i} biWidth=${biWidth}`);
    if (biHeight !== size * 2) fail(`frame ${i} biHeight=${biHeight}`);
    if (biPlanes !== 1) fail(`frame ${i} biPlanes=${biPlanes}`);
    if (biBitCount !== 32) fail(`frame ${i} biBitCount=${biBitCount}`);
    if (biCompression !== 0) fail(`frame ${i} biCompression=${biCompression}`);
    const expectedBytes = 40 + size * size * 4 + Math.ceil(size / 32) * 4 * size;
    if (bytes !== expectedBytes) fail(`frame ${i} bytes=${bytes} != ${expectedBytes}`);
    if (biSizeImage !== expectedBytes - 40) fail(`frame ${i} biSizeImage=${biSizeImage}`);
    frames.push({ size, kind: "dib" });
  }
  if (expectedOffset > buf.length) fail("trailing data truncated");
  return frames;
}

function buildIco(images) {
  // 256px 使用 PNG 压缩（Vista+ 标准做法），小尺寸使用 rc.exe 兼容的 32bpp DIB。
  const frames = images.map(({ size, png, rgba }) => ({
    size,
    data: size >= 256 ? png : buildDib({ size, rgba }),
  }));
  const header = Buffer.alloc(6);
  header.writeUInt16LE(0, 0);
  header.writeUInt16LE(1, 2);
  header.writeUInt16LE(frames.length, 4);
  const entries = [];
  let offset = 6 + frames.length * 16;
  for (const { size, data } of frames) {
    const entry = Buffer.alloc(16);
    entry[0] = size >= 256 ? 0 : size;
    entry[1] = size >= 256 ? 0 : size;
    entry[2] = 0; // bColorCount：>=8bpp 时为 0
    entry[3] = 0;
    entry.writeUInt16LE(1, 4); // wPlanes
    entry.writeUInt16LE(32, 6); // wBitCount
    entry.writeUInt32LE(data.length, 8); // 目录项必须为小端
    entry.writeUInt32LE(offset, 12);
    entries.push(entry);
    offset += data.length;
  }
  const ico = Buffer.concat([header, ...entries, ...frames.map((f) => f.data)]);
  validateIco(ico);
  return ico;
}

function buildIcns(images) {
  // 类型 -> 像素尺寸（含 Retina 别名）。
  const map = [
    ["icp4", 16],
    ["icp5", 32],
    ["icp6", 64],
    ["ic07", 128],
    ["ic08", 256],
    ["ic09", 512],
    ["ic10", 1024],
    ["ic11", 32],
    ["ic12", 64],
    ["ic13", 256],
    ["ic14", 512],
  ];
  const bySize = new Map(images.map((i) => [i.size, i.png]));
  const parts = map.map(([type, size]) => {
    const data = bySize.get(size);
    if (!data) throw new Error(`missing ${size}px image for ${type}`);
    const head = Buffer.alloc(8);
    head.write(type, 0, "ascii");
    head.writeUInt32BE(8 + data.length, 4);
    return Buffer.concat([head, data]);
  });
  const body = Buffer.concat(parts);
  const head = Buffer.alloc(8);
  head.write("icns", 0, "ascii");
  head.writeUInt32BE(8 + body.length, 4);
  return Buffer.concat([head, body]);
}

const sourceImage = decodePng(readFileSync(source));
const sizes = [16, 24, 32, 48, 64, 128, 256, 512, 1024];
const icoSizes = [16, 24, 32, 48, 64, 128, 256];
const resized = new Map();
for (const size of sizes) {
  const image = resizeImage(sourceImage, size);
  resized.set(size, { ...image, png: encodePng(image) });
}

for (const [name, size] of [
  ["32x32.png", 32],
  ["128x128.png", 128],
  ["128x128@2x.png", 256],
  ["icon.png", 1024],
]) {
  writeFileSync(join(iconDir, name), resized.get(size).png);
}
writeFileSync(
  join(iconDir, "icon.ico"),
  buildIco(icoSizes.map((size) => ({ size, ...resized.get(size) }))),
);
writeFileSync(
  join(iconDir, "icon.icns"),
  buildIcns(sizes.filter((s) => s !== 48).map((size) => ({ size, png: resized.get(size).png }))),
);

console.log(
  `icons written: ${sizes.join(",")} px; ico(${icoSizes.join(",")})=` +
    `${readFileSync(join(iconDir, "icon.ico")).length}B ` +
    `icns=${readFileSync(join(iconDir, "icon.icns")).length}B`,
);
