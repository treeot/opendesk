/**
 * Helpers for clipboard images: a cheap key to spot an unchanged image, and
 * scaling a PNG down until the host will accept it.
 */

/**
 * Largest PNG we send. The host drops Data frames over 256 KiB, and the
 * message adds a header, sealing and framing on top of the PNG.
 */
export const MAX_CLIPBOARD_PNG = 255 * 1024 - 24;

/** FNV-1a over the bytes plus the length, enough to spot the same image. */
export function contentKey(bytes: Uint8Array): string {
  let hash = 0x811c9dc5;
  for (let index = 0; index < bytes.length; index += 1) {
    hash = Math.imul(hash ^ bytes[index], 0x01000193);
  }
  return `${bytes.length}:${(hash >>> 0).toString(16)}`;
}

/** Scale factor for the next try, from how far over the limit we are. */
export function nextScale(size: number, limit = MAX_CLIPBOARD_PNG): number {
  return Math.min(0.9, Math.sqrt(limit / size) * 0.9);
}

/**
 * The image as a PNG that fits `MAX_CLIPBOARD_PNG`, scaled down if needed,
 * with its size. Null if it can't be decoded or still doesn't fit.
 */
export async function fitPng(blob: Blob): Promise<{ width: number; height: number; png: Uint8Array } | null> {
  const bitmap = await createImageBitmap(blob);
  try {
    let width = bitmap.width;
    let height = bitmap.height;
    if (!width || !height) return null;
    let out = blob;
    for (let tries = 0; out.size > MAX_CLIPBOARD_PNG; tries += 1) {
      if (tries === 4) return null;
      const scale = nextScale(out.size);
      width = Math.max(1, Math.floor(width * scale));
      height = Math.max(1, Math.floor(height * scale));
      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      const context = canvas.getContext("2d");
      if (!context) return null;
      context.drawImage(bitmap, 0, 0, width, height);
      const next = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/png"));
      if (!next) return null;
      out = next;
    }
    return { width, height, png: new Uint8Array(await out.arrayBuffer()) };
  } finally {
    bitmap.close();
  }
}
