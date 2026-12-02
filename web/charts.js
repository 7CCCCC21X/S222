// Charts: a canvas scatter for the gap overview, an SVG chart for series in the
// detail view, and the sparkline of a stat tile. Colours come from the CSS roles.

import { h, svg, niceTicks, cents, signedCents } from "./util.js";

const role = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

/** Redraws when the element's width changes. */
function onResize(element, redraw) {
  let width = 0;
  new ResizeObserver(() => {
    if (element.clientWidth !== width) {
      width = element.clientWidth;
      redraw();
    }
  }).observe(element);
}

/** Places a tooltip next to a point of its container, flipping at the edges. */
function placeTooltip(tip, container, x, y) {
  tip.hidden = false;
  const pad = 12;
  const { offsetWidth: w, offsetHeight: hgt } = tip;
  const left = x + pad + w > container.clientWidth ? Math.max(0, x - pad - w) : x + pad;
  const top = y + pad + hgt > container.clientHeight ? Math.max(0, y - pad - hgt) : y + pad;
  tip.style.left = `${left}px`;
  tip.style.top = `${top}px`;
}

/** One line of a tooltip: a colour key, a name, and the value leading in strong ink. */
function tooltipRow({ name, color, line, value }) {
  const key = color ? h("i", { class: line ? "key line" : "key", style: { background: color } }) : null;
  return h("div", { class: "tt-row" }, h("span", null, key, name), h("b", null, value));
}

function fillTooltip(tip, { title, rows, foot }) {
  tip.replaceChildren(
    title ? h("div", { class: "tt-title" }, title) : null,
    ...rows.map(tooltipRow),
    foot ? h("div", { class: "tt-row", style: { marginTop: "4px" } }, h("span", null, foot)) : "",
  );
}

// ── sparkline ──────────────────────────────────────────────────────────────

/** A stat tile's trend: a quiet line with the latest value marked. */
export function sparkline(values, { width = 96, height = 30 } = {}) {
  const usable = values.filter((v) => Number.isFinite(v));
  if (usable.length < 2) return null;
  // Thin a long history to about one point per two pixels.
  const stride = Math.max(1, Math.ceil(usable.length / (width / 2)));
  const points = usable.filter((_, i) => (usable.length - 1 - i) % stride === 0);
  const [min, max] = [Math.min(...points), Math.max(...points)];
  const pad = 4;
  const x = (i) => pad + (i * (width - 2 * pad)) / (points.length - 1);
  const y = (v) => (max === min ? height / 2 : height - pad - ((v - min) * (height - 2 * pad)) / (max - min));
  const path = points.map((v, i) => `${i ? "L" : "M"}${x(i).toFixed(1)},${y(v).toFixed(1)}`).join("");
  return svg(
    "svg",
    { class: "spark", viewBox: `0 0 ${width} ${height}`, "aria-hidden": "true" },
    svg("path", { d: path }),
    svg("circle", { cx: x(points.length - 1), cy: y(points.at(-1)), r: 3 }),
  );
}

// ── gap scatter ────────────────────────────────────────────────────────────

/** Gaps within half a cent are drawn on a linear scale, larger ones on a log scale. */
const LINEAR_BELOW = 0.005;
const symlog = (v) => Math.sign(v) * Math.log10(1 + Math.abs(v) / LINEAR_BELOW);
const GAP_TICKS = [0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.5];
const GAP_LIMITS = [0.02, 0.05, 0.1, 0.2, 0.5, 1];
/**
 * Prices crowd towards 0 and 100¢, where most locked-in gaps are found, so the
 * price axis is spaced by log-odds: 1¢ to 2¢ gets as much room as 50¢ to 67¢.
 */
const PRICE_RANGE = [0.001, 0.999];
const PRICE_TICKS = [0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.3, 0.5, 0.7, 0.8, 0.9, 0.95, 0.98, 0.99, 0.995, 0.998];
const logit = (p) => Math.log(p / (1 - p));
const priceScale = (p) => {
  const [lo, hi] = PRICE_RANGE.map(logit);
  return (logit(Math.min(PRICE_RANGE[1], Math.max(PRICE_RANGE[0], p))) - lo) / (hi - lo);
};
/** A dot is picked when the pointer is within this many pixels of it. */
const PICK_RADIUS = 24;

/**
 * One dot per market: x is Polymarket's mid price, y how far Predict's mid sits
 * above it. Markets whose books cross after fees are emphasised; the rest are context.
 */
export class GapChart {
  constructor(root, { onPick, titleOf }) {
    this.root = root;
    this.canvas = root.querySelector("canvas");
    this.tip = root.querySelector(".tooltip");
    this.emptyEl = root.querySelector(".empty");
    this.onPick = onPick;
    this.titleOf = titleOf;
    this.points = [];
    this.limit = GAP_LIMITS[0];
    this.hover = null;
    this.height = Number(this.canvas.getAttribute("height")) || 340;
    onResize(root, () => this.draw());
    this.canvas.addEventListener("pointermove", (event) => this.onMove(event));
    this.canvas.addEventListener("pointerleave", () => this.setHover(null));
    this.canvas.addEventListener("click", () => this.hover && this.onPick(this.hover.id));
  }

  /** `points` are `[id, Polymarket mid, gap, net edge or null]`. */
  setPoints(points, emptyText) {
    this.points = points.map(([id, x, gap, net]) => ({ id, x, gap, net, arb: net != null && net > 0 }));
    const widest = this.points.reduce((m, p) => Math.max(m, Math.abs(p.gap)), 0);
    this.limit = GAP_LIMITS.find((l) => l >= widest) ?? 1;
    this.emptyEl.hidden = this.points.length > 0;
    this.emptyEl.textContent = emptyText;
    this.setHover(null);
    this.draw();
  }

  frame() {
    const width = this.root.clientWidth;
    const plot = { left: 46, right: width - 14, top: 22, bottom: this.height - 30 };
    const span = symlog(this.limit);
    return {
      width,
      plot,
      px: (x) => plot.left + priceScale(x) * (plot.right - plot.left),
      py: (gap) => (plot.top + plot.bottom) / 2 - (symlog(gap) / span) * ((plot.bottom - plot.top) / 2),
    };
  }

  draw() {
    const { width, plot, px, py } = this.frame();
    if (!width) return;
    const ratio = window.devicePixelRatio || 1;
    const canvas = this.canvas;
    canvas.width = Math.round(width * ratio);
    canvas.height = Math.round(this.height * ratio);
    canvas.style.height = `${this.height}px`;
    const ctx = canvas.getContext("2d");
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
    ctx.clearRect(0, 0, width, this.height);

    const [ink2, grid, axis, surface, muted, good] = ["--ink-2", "--grid", "--axis", "--surface", "--muted-mark", "--good"].map(role);
    ctx.font = `11px ${role("--font")}`;
    ctx.lineWidth = 1;
    const hairline = (x1, y1, x2, y2, color) => {
      ctx.strokeStyle = color;
      ctx.beginPath();
      ctx.moveTo(Math.round(x1) + 0.5, Math.round(y1) + 0.5);
      ctx.lineTo(Math.round(x2) + 0.5, Math.round(y2) + 0.5);
      ctx.stroke();
    };

    // Horizontal grid: one line per gap tick, the zero line a shade stronger.
    ctx.fillStyle = ink2;
    ctx.textAlign = "right";
    ctx.textBaseline = "middle";
    for (const tick of [0, ...GAP_TICKS.filter((t) => t <= this.limit).flatMap((t) => [t, -t])]) {
      hairline(plot.left, py(tick), plot.right, py(tick), tick === 0 ? axis : grid);
      ctx.fillText(tick === 0 ? "0" : signedCents(tick, Math.abs(tick) < 0.01 ? 1 : 0), plot.left - 8, py(tick));
    }
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    for (const tick of PRICE_TICKS) {
      hairline(px(tick), plot.bottom, px(tick), plot.bottom + 4, axis);
      ctx.fillText(cents(tick, 1), px(tick), plot.bottom + 8);
    }
    ctx.textAlign = "left";
    ctx.textBaseline = "alphabetic";
    ctx.fillText("↑ Predict 更贵", plot.left + 6, plot.top + 6);
    ctx.fillText("↓ Predict 更便宜", plot.left + 6, plot.bottom - 8);
    ctx.textAlign = "right";
    ctx.fillText("Polymarket 中间价 →", plot.right, plot.bottom - 8);

    // Context first, the emphasised markets on top with a surface ring.
    ctx.fillStyle = muted;
    ctx.globalAlpha = 0.7;
    for (const p of this.points) {
      if (p.arb) continue;
      ctx.beginPath();
      ctx.arc(px(p.x), py(p.gap), 2.5, 0, 2 * Math.PI);
      ctx.fill();
    }
    ctx.globalAlpha = 1;
    ctx.strokeStyle = surface;
    ctx.lineWidth = 2;
    ctx.fillStyle = good;
    for (const p of this.points) {
      if (!p.arb) continue;
      ctx.beginPath();
      ctx.arc(px(p.x), py(p.gap), 5, 0, 2 * Math.PI);
      ctx.fill();
      ctx.stroke();
    }
    if (this.hover) {
      const p = this.hover;
      ctx.lineWidth = 2;
      ctx.strokeStyle = role("--ink");
      ctx.fillStyle = p.arb ? good : muted;
      ctx.beginPath();
      ctx.arc(px(p.x), py(p.gap), p.arb ? 6 : 4.5, 0, 2 * Math.PI);
      ctx.fill();
      ctx.stroke();
    }
  }

  onMove(event) {
    const { px, py } = this.frame();
    const box = this.canvas.getBoundingClientRect();
    const [mx, my] = [event.clientX - box.left, event.clientY - box.top];
    // The pointer only has to be closest; an emphasised dot wins over the crowd around it.
    let best = null;
    let bestScore = Infinity;
    for (const p of this.points) {
      const distance = Math.hypot(px(p.x) - mx, py(p.gap) - my);
      if (distance > PICK_RADIUS) continue;
      const score = p.arb ? distance * 0.5 : distance;
      if (score < bestScore) {
        best = p;
        bestScore = score;
      }
    }
    this.setHover(best);
  }

  setHover(point) {
    if (point === this.hover) return;
    this.hover = point;
    this.canvas.style.cursor = point ? "pointer" : "default";
    this.draw();
    if (!point) {
      this.tip.hidden = true;
      return;
    }
    fillTooltip(this.tip, {
      title: this.titleOf(point.id),
      rows: [
        { name: "Predict 中间价", color: role("--predict"), value: cents(point.x + point.gap) },
        { name: "Polymarket 中间价", color: role("--poly"), value: cents(point.x) },
        { name: "中间价差", value: signedCents(point.gap) },
        ...(point.net == null ? [] : [{ name: "扣费后净价差", value: signedCents(point.net) }]),
      ],
      foot: "点击查看盘口详情",
    });
    const { px, py } = this.frame();
    placeTooltip(this.tip, this.root, px(point.x), py(point.gap));
  }
}

// ── series chart ───────────────────────────────────────────────────────────

/**
 * An SVG chart of one or more series on shared axes, with a crosshair readout.
 *
 * update({
 *   height, series: [{ name, color, points: [[x, y]], area, endLabel }],
 *   xDomain, yDomain, xTicks, xFormat, yFormat, yTickCount,
 *   rects: [{ x0, x1, y0, y1, fill, opacity }], markers: [{ x, y, color }],
 *   readout: (x) => ({ x, title, rows: [{ name, color, value, y }] }),
 *   emptyText,
 * })
 */
export class SeriesChart {
  constructor(root) {
    this.root = root;
    this.root.classList.add("chart");
    this.tip = h("div", { class: "tooltip", hidden: true });
    this.options = null;
    onResize(root, () => this.render());
  }

  update(options) {
    this.options = options;
    this.render();
  }

  render() {
    const o = this.options;
    const width = this.root.clientWidth;
    if (!o || !width) return;
    const height = o.height ?? 220;
    const all = o.series.flatMap((s) => s.points);
    if (all.length < 2) {
      this.root.replaceChildren(
        h("div", { style: { height: `${height}px` } }),
        h("div", { class: "empty" }, o.emptyText ?? "暂无数据"),
      );
      return;
    }

    const labelled = o.series.filter((s) => s.endLabel);
    const plot = { left: o.marginLeft ?? 46, right: width - (labelled.length ? 84 : 14), top: 12, bottom: height - 26 };
    const [x0, x1] = o.xDomain ?? [Math.min(...all.map((p) => p[0])), Math.max(...all.map((p) => p[0]))];
    let [y0, y1] = o.yDomain ?? [Math.min(...all.map((p) => p[1])), Math.max(...all.map((p) => p[1]))];
    if (!o.yDomain) {
      // Breathing room, and a visible band when every value is the same.
      const padding = (y1 - y0) * 0.12 || Math.max(Math.abs(y1) * 0.05, 0.002);
      [y0, y1] = [y0 - padding, y1 + padding];
    }
    const px = (x) => plot.left + ((x - x0) / (x1 - x0 || 1)) * (plot.right - plot.left);
    const py = (y) => plot.bottom - ((y - y0) / (y1 - y0 || 1)) * (plot.bottom - plot.top);
    const xFormat = o.xFormat ?? String;
    const yFormat = o.yFormat ?? String;

    const root = svg("svg", { viewBox: `0 0 ${width} ${height}`, height, role: "img", "aria-label": o.label ?? "" });
    for (const tick of niceTicks(y0, y1, o.yTickCount ?? 4)) {
      root.append(
        svg("line", { class: "grid", x1: plot.left, x2: plot.right, y1: py(tick), y2: py(tick) }),
        svg("text", { x: plot.left - 8, y: py(tick), "text-anchor": "end", "dominant-baseline": "middle" }, yFormat(tick)),
      );
    }
    root.append(svg("line", { class: "axis", x1: plot.left, x2: plot.right, y1: plot.bottom, y2: plot.bottom }));
    const xTicks = o.xTicks ?? [0, 0.25, 0.5, 0.75, 1].map((f) => x0 + f * (x1 - x0));
    for (const tick of xTicks) {
      // Keep a label at either end of the axis from spilling out of the plot.
      const anchor = px(tick) - plot.left < 24 ? "start" : plot.right - px(tick) < 24 ? "end" : "middle";
      root.append(
        svg("line", { class: "axis", x1: px(tick), x2: px(tick), y1: plot.bottom, y2: plot.bottom + 4 }),
        svg("text", { x: px(tick), y: plot.bottom + 17, "text-anchor": anchor }, xFormat(tick)),
      );
    }

    for (const r of o.rects ?? []) {
      const [left, right] = [px(Math.max(r.x0, x0)), px(Math.min(r.x1, x1))];
      const [top, bottom] = [py(Math.min(r.y1, y1)), py(Math.max(r.y0, y0))];
      if (right > left && bottom > top) {
        root.append(svg("rect", { x: left, y: top, width: right - left, height: bottom - top, fill: r.fill, opacity: r.opacity ?? 0.14 }));
      }
    }

    const clipId = `clip-${Math.random().toString(36).slice(2)}`;
    root.append(
      svg("clipPath", { id: clipId }, svg("rect", { x: plot.left, y: plot.top - 4, width: plot.right - plot.left, height: plot.bottom - plot.top + 8 })),
    );
    for (const s of o.series) {
      if (s.points.length < 1) continue;
      const line = s.points.map(([x, y], i) => `${i ? "L" : "M"}${px(x).toFixed(1)},${py(y).toFixed(1)}`).join("");
      if (s.area) {
        const [first, last] = [s.points[0], s.points.at(-1)];
        root.append(
          svg("path", {
            d: `${line}L${px(last[0]).toFixed(1)},${plot.bottom}L${px(first[0]).toFixed(1)},${plot.bottom}Z`,
            fill: s.color,
            opacity: 0.1,
            "clip-path": `url(#${clipId})`,
          }),
        );
      }
      root.append(svg("path", { class: "series", d: line, stroke: s.color, "clip-path": `url(#${clipId})` }));
    }
    // End dots, and a direct label each where the ends are far enough apart to carry one.
    const ends = o.series.filter((s) => s.points.length && s.endDot !== false).map((s) => ({ s, x: px(s.points.at(-1)[0]), y: py(s.points.at(-1)[1]) }));
    const roomy = labelled.every((a) => labelled.every((b) => a === b || Math.abs(py(a.points.at(-1)[1]) - py(b.points.at(-1)[1])) >= 14));
    for (const { s, x, y } of ends) {
      if (x < plot.left - 1 || x > plot.right + 1) continue;
      root.append(svg("circle", { class: "end-dot", cx: x, cy: y, r: 4, fill: s.color }));
      if (s.endLabel && roomy) {
        root.append(svg("text", { class: "label", x: x + 8, y, "dominant-baseline": "middle" }, s.endLabel));
      }
    }
    for (const m of o.markers ?? []) {
      if (m.x < x0 || m.x > x1) continue;
      root.append(svg("circle", { class: "end-dot", cx: px(m.x), cy: py(m.y), r: 4.5, fill: m.color }));
    }

    // Hover layer: the crosshair finds the x; the readout lists every series there.
    const crosshair = svg("line", { class: "crosshair", y1: plot.top, y2: plot.bottom, visibility: "hidden" });
    const dots = svg("g");
    const overlay = svg("rect", {
      x: plot.left,
      y: plot.top,
      width: plot.right - plot.left,
      height: plot.bottom - plot.top,
      fill: "transparent",
      tabindex: o.readout ? 0 : null,
    });
    root.append(crosshair, dots, overlay);
    const hide = () => {
      crosshair.setAttribute("visibility", "hidden");
      dots.replaceChildren();
      this.tip.hidden = true;
    };
    const show = (xValue, pointerY) => {
      const reading = o.readout?.(Math.min(x1, Math.max(x0, xValue)));
      if (!reading) return hide();
      const cx = px(reading.x);
      crosshair.setAttribute("x1", cx);
      crosshair.setAttribute("x2", cx);
      crosshair.setAttribute("visibility", "visible");
      dots.replaceChildren(
        ...reading.rows.filter((r) => r.y != null && r.color).map((r) => svg("circle", { class: "end-dot", cx, cy: py(r.y), r: 4, fill: r.color })),
      );
      fillTooltip(this.tip, { title: reading.title, rows: reading.rows.map((r) => ({ ...r, line: true })) });
      placeTooltip(this.tip, this.root, cx, pointerY ?? plot.top);
    };
    if (o.readout) {
      let focusX = x1;
      overlay.addEventListener("pointermove", (event) => {
        const box = root.getBoundingClientRect();
        focusX = x0 + ((event.clientX - box.left - plot.left) / (plot.right - plot.left)) * (x1 - x0);
        show(focusX, event.clientY - box.top);
      });
      overlay.addEventListener("pointerleave", hide);
      // Keyboard: focus shows the latest reading, the arrow keys step through the rest.
      overlay.addEventListener("focus", () => show(focusX));
      overlay.addEventListener("blur", hide);
      overlay.addEventListener("keydown", (event) => {
        const direction = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
        if (!direction) return;
        event.preventDefault();
        focusX = Math.min(x1, Math.max(x0, focusX + (direction * (x1 - x0)) / 40));
        show(focusX);
      });
    }

    this.tip.hidden = true;
    this.root.replaceChildren(root, this.tip);
  }
}

/**
 * A readout for time series: snaps to the nearest timestamp any series has, and
 * reports each series' latest value at or before it.
 */
export function timeReadout(series, { xFormat, yFormat, extra }) {
  const stamps = [...new Set(series.flatMap((s) => s.points.map((p) => p[0])))].sort((a, b) => a - b);
  return (x) => {
    if (!stamps.length) return null;
    let lo = 0;
    let hi = stamps.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (stamps[mid] < x) lo = mid + 1;
      else hi = mid;
    }
    const at = lo > 0 && x - stamps[lo - 1] < stamps[lo] - x ? stamps[lo - 1] : stamps[lo];
    const values = series.map((s) => {
      let found = null;
      for (const p of s.points) {
        if (p[0] > at) break;
        found = p;
      }
      return found?.[1] ?? null;
    });
    const rows = series.map((s, i) => ({ name: s.name, color: s.color, value: values[i] == null ? "—" : yFormat(values[i]), y: values[i] }));
    return { x: at, title: xFormat(at), rows: [...rows, ...(extra?.(values) ?? [])] };
  };
}
