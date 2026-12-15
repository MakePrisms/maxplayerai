/**
 * The browser's MediaEnv (media.ts): XMLHttpRequest for upload progress, blob: URLs, canvas
 * re-encoding with createImageBitmap, IntersectionObserver for lazy previews, the pinned blurhash
 * decoder drawing into a canvas (no network), and saving through an <a download>.
 */
import { decode, isBlurhashValid } from "blurhash";
import type { MediaEnv, XhrLike } from "./media.ts";

/** Pixels the blurhash placeholder is decoded at; CSS scales it to the preview box. */
const BLUR_PX = 32;

export function browserMedia(win: Window & typeof globalThis): MediaEnv {
  return {
    xhr: () => new win.XMLHttpRequest() as unknown as XhrLike,
    createObjectURL: (b) => win.URL.createObjectURL(b),
    revokeObjectURL: (u) => win.URL.revokeObjectURL(u),
    async reencode(b, mime) {
      if (typeof win.createImageBitmap !== "function") return null;
      let bmp: ImageBitmap;
      try {
        bmp = await win.createImageBitmap(b, { imageOrientation: "from-image" });
      } catch {
        return null;
      }
      try {
        const canvas = win.document.createElement("canvas");
        canvas.width = bmp.width;
        canvas.height = bmp.height;
        const ctx = canvas.getContext("2d");
        if (!ctx) return null;
        ctx.drawImage(bmp, 0, 0);
        return await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, mime, 0.92));
      } catch {
        return null;
      } finally {
        bmp.close();
      }
    },
    whenVisible(el, cb) {
      if (typeof win.IntersectionObserver !== "function") {
        cb();
        return () => undefined;
      }
      const io = new win.IntersectionObserver((entries) => {
        if (!entries.some((e) => e.isIntersecting)) return;
        io.disconnect();
        cb();
      }, { rootMargin: "200px" });
      io.observe(el);
      return () => io.disconnect();
    },
    blurhash(canvas, hash) {
      try {
        if (!isBlurhashValid(hash).result) return false;
        const pixels = decode(hash, BLUR_PX, BLUR_PX);
        canvas.width = BLUR_PX;
        canvas.height = BLUR_PX;
        const ctx = canvas.getContext("2d");
        if (!ctx) return false;
        const img = ctx.createImageData(BLUR_PX, BLUR_PX);
        img.data.set(pixels);
        ctx.putImageData(img, 0, 0);
        return true;
      } catch {
        return false;
      }
    },
    save(doc, blob, name) {
      // application/octet-stream: the browser saves it and never opens it in a tab (§3.3).
      const url = win.URL.createObjectURL(new Blob([blob], { type: "application/octet-stream" }));
      const a = doc.createElement("a");
      a.href = url;
      a.download = name;
      a.rel = "noopener";
      a.hidden = true;
      doc.body.appendChild(a);
      a.click();
      a.remove();
      win.setTimeout(() => win.URL.revokeObjectURL(url), 60_000);
    },
  };
}
