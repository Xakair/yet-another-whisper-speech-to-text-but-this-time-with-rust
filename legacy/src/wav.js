// Minimal WAV reader -> 16 kHz mono Float32 PCM.
export function decodeWav(buffer) {
  const view = new DataView(buffer.buffer, buffer.byteOffset, buffer.byteLength);
  const tag = (o) => String.fromCharCode(...buffer.subarray(o, o + 4));
  if (tag(0) !== "RIFF" || tag(8) !== "WAVE") throw new Error("Not a WAV file.");
  let format, channels, rate, bits, data;
  for (let o = 12; o + 8 <= buffer.length;) {
    const id = tag(o);
    const size = view.getUint32(o + 4, true);
    if (id === "fmt ") {
      format = view.getUint16(o + 8, true);
      channels = view.getUint16(o + 10, true);
      rate = view.getUint32(o + 12, true);
      bits = view.getUint16(o + 22, true);
      if (format === 0xfffe) format = view.getUint16(o + 32, true);
    } else if (id === "data") {
      data = { offset: o + 8, size: Math.min(size, buffer.length - o - 8) };
    }
    o += 8 + size + (size & 1);
  }
  if (!format || !data) throw new Error("WAV is missing fmt or data chunk.");
  const bytes = bits / 8;
  const frames = Math.floor(data.size / (bytes * channels));
  const mono = new Float32Array(frames);
  for (let i = 0; i < frames; i++) {
    let sum = 0;
    for (let c = 0; c < channels; c++) {
      const at = data.offset + (i * channels + c) * bytes;
      if (format === 3 && bits === 32) sum += view.getFloat32(at, true);
      else if (format === 1 && bits === 16) sum += view.getInt16(at, true) / 32768;
      else if (format === 1 && bits === 24) sum += ((view.getUint8(at) | (view.getUint8(at + 1) << 8) | (view.getInt8(at + 2) << 16)) / 8388608);
      else if (format === 1 && bits === 32) sum += view.getInt32(at, true) / 2147483648;
      else if (format === 1 && bits === 8) sum += (view.getUint8(at) - 128) / 128;
      else throw new Error(`Unsupported WAV encoding (format ${format}, ${bits} bit).`);
    }
    mono[i] = sum / channels;
  }
  return resample(mono, rate, 16000);
}

export function resample(input, from, to) {
  if (from === to) return input;
  const ratio = from / to;
  const out = new Float32Array(Math.floor(input.length / ratio));
  // Box-filter when downsampling to limit aliasing, then linear interpolation.
  const width = Math.max(1, Math.floor(ratio));
  for (let i = 0; i < out.length; i++) {
    const pos = i * ratio;
    const base = Math.floor(pos);
    if (width > 1) {
      let sum = 0;
      for (let k = 0; k < width && base + k < input.length; k++) sum += input[base + k];
      out[i] = sum / width;
    } else {
      const frac = pos - base;
      out[i] = input[base] * (1 - frac) + (input[base + 1] ?? input[base]) * frac;
    }
  }
  return out;
}
