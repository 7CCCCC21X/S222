// DOM builders and number formatting shared by the dashboard.

const SVG_NS = "http://www.w3.org/2000/svg";

function build(el, attrs, children) {
  for (const [key, value] of Object.entries(attrs || {})) {
    if (value == null || value === false) continue;
    if (key === "class") el.setAttribute("class", value);
    else if (key === "dataset") Object.assign(el.dataset, value);
    else if (key === "style" && typeof value === "object") Object.assign(el.style, value);
    else if (key.startsWith("on") && typeof value === "function") el.addEventListener(key.slice(2), value);
    else el.setAttribute(key, value === true ? "" : value);
  }
  for (const child of children.flat(Infinity)) {
    if (child == null || child === false) continue;
    // Text always goes in as a text node: market names come from the venues' APIs.
    el.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return el;
}

/** Creates an HTML element. Strings among the children become text nodes. */
export function h(tag, attrs, ...children) {
  return build(document.createElement(tag), attrs, children);
}

/** Creates an SVG element. */
export function svg(tag, attrs, ...children) {
  return build(document.createElementNS(SVG_NS, tag), attrs, children);
}

/**
 * Replaces what an element holds, taking children as `h` does: nested arrays are
 * flattened, and null or false leave nothing (where `replaceChildren` would write "null").
 */
export function fill(el, ...children) {
  el.replaceChildren();
  return build(el, null, children);
}

export const $ = (selector, root = document) => root.querySelector(selector);

/** Drops trailing zeros after a decimal point: "98.40" -> "98.4", "50.00" -> "50". */
function trimZeros(text) {
  return text.includes(".") ? text.replace(/0+$/, "").replace(/\.$/, "") : text;
}

const DASH = "—";

/** A price in (0, 1) as cents: 0.9845 -> "98.45¢". */
export function cents(price, maxDecimals = 2) {
  if (price == null || !Number.isFinite(price)) return DASH;
  return `${trimZeros((price * 100).toFixed(maxDecimals))}¢`;
}

/** A price difference as signed cents: 0.0068 -> "+0.68¢". */
export function signedCents(value, decimals = 2) {
  if (value == null || !Number.isFinite(value)) return DASH;
  const c = value * 100;
  const magnitude = Math.abs(c).toFixed(decimals);
  if (Number(magnitude) === 0) return `${magnitude}¢`;
  return `${c > 0 ? "+" : "−"}${magnitude}¢`;
}

/** US dollars: "$83.95", "$20,080". */
export function usd(value) {
  if (value == null || !Number.isFinite(value)) return DASH;
  const abs = Math.abs(value);
  const sign = value < 0 ? "−" : "";
  if (abs >= 1000) return `${sign}$${Math.round(abs).toLocaleString("en-US")}`;
  return `${sign}$${abs.toFixed(2)}`;
}

/** Whole US dollars, for volumes and liquidity: "$0", "$4,351". */
export function usdWhole(value) {
  if (value == null || !Number.isFinite(value)) return DASH;
  return `${value < 0 ? "−" : ""}$${Math.round(Math.abs(value)).toLocaleString("en-US")}`;
}

/** US dollars, shortened for headline figures: "$256K", "$1.23M". */
export function usdCompact(value) {
  if (value == null || !Number.isFinite(value)) return DASH;
  const abs = Math.abs(value);
  if (abs >= 1e6) return `$${trimZeros((value / 1e6).toFixed(2))}M`;
  if (abs >= 1e4) return `$${trimZeros((value / 1e3).toFixed(abs >= 1e5 ? 0 : 1))}K`;
  if (abs >= 1000) return `$${Math.round(value).toLocaleString("en-US")}`;
  // Whole dollars stay bare; anything else keeps its cents ("$488.10", not "$488.1").
  return Number.isInteger(value) ? `$${value}` : `$${value.toFixed(2)}`;
}

/** A ratio as a percentage: 0.0042 -> "0.42%". */
export function pct(ratio) {
  if (ratio == null || !Number.isFinite(ratio)) return DASH;
  const p = ratio * 100;
  const abs = Math.abs(p);
  if (abs >= 10000) return p > 0 ? ">9999%" : "<−9999%";
  const decimals = abs >= 100 ? 0 : abs >= 10 ? 1 : 2;
  return `${p < 0 ? "−" : ""}${Math.abs(p).toFixed(decimals)}%`;
}

/** A count of shares or markets. */
export function count(value, maxDecimals = 0) {
  if (value == null || !Number.isFinite(value)) return DASH;
  // `|| 0` turns a negative zero into a plain one: nothing is not "-0".
  return (value || 0).toLocaleString("en-US", { maximumFractionDigits: maxDecimals });
}

/** Time left until a market ends. */
export function daysLeft(days) {
  if (days == null || !Number.isFinite(days)) return DASH;
  // Past the date the venue expected: still trading, waiting to be settled.
  if (days < 0) return "待结算";
  if (days < 1) return `${Math.max(1, Math.round(days * 24))} 小时`;
  if (days < 10) return `${trimZeros(days.toFixed(1))} 天`;
  if (days < 730) return `${Math.round(days)} 天`;
  return `${(days / 365).toFixed(1)} 年`;
}

/** How long ago a moment was, coarsely. */
export function ago(ms) {
  if (ms == null || !Number.isFinite(ms)) return DASH;
  const seconds = Math.max(0, Math.round(ms / 1000));
  if (seconds < 60) return `${seconds} 秒前`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} 分钟前`;
  return `${Math.round(seconds / 3600)} 小时前`;
}

const pad = (n) => String(n).padStart(2, "0");

/** A unix time in seconds as local "MM-DD HH:mm". */
export function dateTime(seconds) {
  const d = new Date(seconds * 1000);
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** A unix time in seconds as local "YYYY-MM-DD HH:mm", for moments that may be years away. */
export function dateTimeYear(seconds) {
  return `${new Date(seconds * 1000).getFullYear()}-${dateTime(seconds)}`;
}

/** A unix time in seconds as local "HH:mm". */
export function clock(seconds) {
  const d = new Date(seconds * 1000);
  return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** A unix time in seconds as local "MM-DD". */
export function monthDay(seconds) {
  const d = new Date(seconds * 1000);
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** Round tick values covering [min, max], about `target` of them. */
export function niceTicks(min, max, target = 5) {
  if (!(max > min)) return [min];
  const rawStep = (max - min) / Math.max(1, target);
  const magnitude = 10 ** Math.floor(Math.log10(rawStep));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * magnitude).find((s) => s >= rawStep);
  const ticks = [];
  for (let v = Math.ceil(min / step) * step; v <= max + step * 1e-9; v += step) {
    ticks.push(Math.abs(v) < step * 1e-9 ? 0 : Number(v.toPrecision(12)));
  }
  return ticks;
}

/**
 * Tick times (unix seconds) covering [from, to] on round local-time boundaries:
 * whole hours for a day, whole days for a week or a month.
 */
export function timeTicks(from, to, target = 5) {
  const HOUR = 3600;
  const steps = [5 * 60, 15 * 60, 30 * 60, HOUR, 2 * HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR, 24 * HOUR, 2 * 24 * HOUR, 7 * 24 * HOUR];
  const step = steps.find((s) => (to - from) / s <= target) ?? steps.at(-1);
  // Local midnight is a multiple of the step once the zone's offset is taken out.
  const offset = new Date(to * 1000).getTimezoneOffset() * 60;
  const ticks = [];
  for (let t = Math.ceil((from - offset) / step) * step + offset; t <= to; t += step) ticks.push(t);
  return ticks;
}

/** Calls `fn` once `wait` ms have passed without another call. */
export function debounce(fn, wait) {
  let timer = null;
  return (...args) => {
    clearTimeout(timer);
    timer = setTimeout(() => fn(...args), wait);
  };
}
