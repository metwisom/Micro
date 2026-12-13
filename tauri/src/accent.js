// --- Accent (system) ---------------------------------------------------------
export function setAccent(hex) {
  const c = (hex || "").replace(/[^0-9a-fA-F]/g, "").slice(0, 6);
  if (c.length !== 6) return;
  const r = parseInt(c.slice(0, 2), 16), g = parseInt(c.slice(2, 4), 16), b = parseInt(c.slice(4, 6), 16);
  // WCAG relative luminance: linearise each channel out of sRGB first. The YIQ luma this used to
  // compute (0.299/0.587/0.114 on gamma-encoded bytes) is a different quantity, and treating it as
  // luminance left saturated greens and cyans well under 3:1 while the code believed they passed.
  const lin = (v) => { const x = v / 255; return x <= 0.04045 ? x / 12.92 : Math.pow((x + 0.055) / 1.055, 2.4); };
  const lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
  const shade = (p) => {
    const f = (v) => Math.max(0, Math.min(255, Math.round(p < 0 ? v * (1 + p) : v + (255 - v) * p)));
    return `rgb(${f(r)}, ${f(g)}, ${f(b)})`;
  };
  // The accent is also used as *text* on the page (see `--accent-on-bg` in styles.css), and the
  // system accent is arbitrary, so push it to a luminance that clears 4.5:1 against the page ground
  // rather than trusting it. Dark ground is #202020 (L 0.0144) -> the text needs L >= 0.34; light
  // ground is #f3f3f3 (L 0.8879) -> the text needs L <= 0.20.
  const darkUi = !window.matchMedia || window.matchMedia("(prefers-color-scheme: dark)").matches;
  const FLOOR = 0.34, CEIL = 0.20; // relative-luminance targets for dark / light ground
  const onBg = darkUi
    ? (lum < FLOOR ? shade((FLOOR - lum) / (1 - lum)) : "#" + c)
    : (lum > CEIL ? shade(-(lum - CEIL) / lum) : "#" + c);
  const s = document.documentElement.style;
  s.setProperty("--accent", "#" + c);
  s.setProperty("--accent-on-bg", onBg);
  // Text ON the accent: pick whichever of black/white actually contrasts better with it. The old
  // fixed 0.6 cut on YIQ luma chose white for mid accents, leaving the primary button near 2:1.
  const onWhite = 1.05 / (lum + 0.05);
  const onBlack = (lum + 0.05) / 0.05;
  s.setProperty("--accent-fg", onBlack >= onWhite ? "#000000" : "#ffffff");
  s.setProperty("--accent-press", shade(-0.15));
  s.setProperty("--accent-hover", shade(lum > 0.4 ? -0.1 : 0.14));
}
