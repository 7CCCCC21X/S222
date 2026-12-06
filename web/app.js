// Spread Radar dashboard: polls the scanner's API and renders the board.

import { $, h, cents, signedCents, usd, usdWhole, usdCompact, pct, count, daysLeft, ago, dateTime, debounce } from "./util.js";
import { GapChart } from "./charts.js";
import { GROUPS, VENUES, venueKey, venueUrl, language, setLanguage, isTranslated, titleOf, otherTitleOf, outcomesOf, tagsOf, rewardTerms, rewardNote, rewardNext, passedOverNote, predictLabelOf } from "./labels.js";
import { setupDrawer, openDrawer, openMarket, refreshDrawer } from "./detail.js";
import { setupTrace, showTrace, redrawTrace, traceStatus } from "./trace.js";

const PAGE = 100;
const MAX_ROWS = 500;

// ── filters ────────────────────────────────────────────────────────────────

const DEFAULTS = {
  mode: "taker",
  sort: "",
  order: "desc",
  q: "",
  groups: "",
  // Single-fixture markets: "none" hides them, "pregame" hides those in play, "all" shows them.
  matches: "none",
  // Time left to the end date: "any", a least number of days, "le7", or "custom" with the two below.
  horizon: "any",
  minDays: "",
  maxDays: "",
  minProfit: "",
  minApy: "",
  minMaker: "0.5",
  maxWidth: "10",
  soloWidth: "",
  minVolume: "",
  minLiquidity: "",
  // Least Predict Points an hour of the reward period running on the market.
  minReward: "",
  // Quote every market for at least this many shares at once, past any dust.
  minShares: "",
  // Buying one outcome outright on Predict: USD to spend on each, which of
  // Polymarket's prices to measure against, which outcome, and the least
  // discount in cents (blank for anything cheaper at all).
  budget: "",
  anchor: "ask",
  outcome: "both",
  minDiscount: "",
  // Least USD that can be bought with every share at least that much cheaper.
  minRoom: "",
  // Widest Polymarket spread, in cents: past it, its prices say little.
  polyWidth: "3",
  // Range of the all-in average price, in cents.
  minPrice: "",
  maxPrice: "",
  minPolyVolume: "",
  // Markets whose outcomes line up by their order alone.
  byIndex: false,
  crossed: false,
  twoSided: false,
  // Only markets with a reward period running.
  rewarded: false,
  resolving: false,
  rounds: false,
  // The wallet lookup: the wallets, how many days back, and how many minutes
  // either side of an opportunity on record a fill may be.
  address: "",
  days: "7",
  window: "5",
};

/** Text inputs and selects, by filter name. */
const INPUTS = {
  q: "#f-q",
  matches: "#f-matches",
  horizon: "#f-horizon",
  minDays: "#f-min-days",
  maxDays: "#f-max-days",
  minProfit: "#f-min-profit",
  minApy: "#f-min-apy",
  minMaker: "#f-min-maker",
  maxWidth: "#f-max-width",
  soloWidth: "#f-solo-width",
  minVolume: "#f-min-volume",
  minLiquidity: "#f-min-liquidity",
  minReward: "#f-min-reward",
  minShares: "#f-min-shares",
  budget: "#f-budget",
  anchor: "#f-anchor",
  outcome: "#f-outcome",
  minDiscount: "#f-min-discount",
  minRoom: "#f-min-room",
  polyWidth: "#f-poly-width",
  minPrice: "#f-min-price",
  maxPrice: "#f-max-price",
  minPolyVolume: "#f-min-poly-volume",
};
const CHECKS = { crossed: "#f-crossed", twoSided: "#f-two-sided", rewarded: "#f-rewarded", resolving: "#f-resolving", rounds: "#f-rounds", byIndex: "#f-by-index" };

/** Polymarket's prices a buy can be measured against. */
const ANCHORS = { ask: "卖一", mid: "中间价", bid: "买一" };

// ── table definitions ──────────────────────────────────────────────────────

const text = (value, cls) => h("span", { class: cls }, value);
const none = () => text("—", "muted");

function quotesCell(venue) {
  const quote = [cents(venue.bid), h("span", { class: "muted" }, " / "), cents(venue.ask)];
  // Quoted for a size: say which top of book was too small to count.
  if (!venue.top) return quote;
  return h("span", { title: passedOverNote(venue.top, sizing()) }, quote, h("span", { class: "cell-sub" }, `第一档 ${cents(venue.top.bid)} / ${cents(venue.top.ask)}`));
}

function signedCell(value, sub) {
  const cls = value == null ? "muted" : value > 0 ? "pos" : "neg";
  return [text(signedCents(value), cls), sub ? h("span", { class: "cell-sub" }, sub) : null];
}

/** The two legs of the better direction: which outcome to buy where, at what price. */
function planCell(row) {
  const edge = row.edge;
  if (!edge) return text("一边没有报价", "muted");
  const [yesVenue, noVenue] = edge.dir === "predict_yes" ? ["predict", "poly"] : ["poly", "predict"];
  const leg = (venue, outcome, price) =>
    h("div", { class: "leg" }, venueKey(venue), `${VENUES[venue]} 买 `, h("b", null, outcome), ` ${cents(price)}`);
  return [leg(yesVenue, outcomesOf(row, yesVenue)[0], edge.yes_price), leg(noVenue, outcomesOf(row, noVenue)[1], edge.no_price)];
}

function hedgeCell(row, side) {
  const bound = side === "buy" ? row.hedge.bid_max : row.hedge.ask_min;
  if (bound == null) return none();
  const best = side === "buy" ? row.predict.bid : row.predict.ask;
  const label = side === "buy" ? "现买一" : "现卖一";
  return [`${side === "buy" ? "≤" : "≥"} ${cents(bound)}`, h("span", { class: "cell-sub" }, `${label} ${cents(best)}`)];
}

/** Predict Points an hour, with what earning them takes, or why nothing is earned right now. */
function rewardCell(row) {
  const { reward, reward_next: next } = row;
  if (!reward && !next) return none();
  const lines = [];
  if (reward?.counting === false) {
    // Rewards are judged on the top of the book as it stands, whatever size the row is quoted for.
    const book = row.predict.top ?? row.predict;
    lines.push(h("span", { class: "cell-sub warn" }, `⚠ 现价差 ${cents(book.ask - book.bid)}，超过 ${cents(reward.max_spread)}`));
  } else if (reward && rewardTerms(reward)) {
    lines.push(h("span", { class: "cell-sub" }, rewardTerms(reward)));
  }
  // A period waiting to start: for a fixture, the higher rate that begins at kick-off.
  if (next) lines.push(h("span", { class: "cell-sub" }, rewardNext(next)));
  return h("span", { title: rewardNote(reward, next) }, reward ? count(reward.rate) : text("—", "muted"), lines);
}

function makerCell(row) {
  const { buy_edge: buy, sell_edge: sell } = row.hedge;
  if (row.maker == null) return none();
  const side = sell != null && (buy == null || sell > buy) ? "挂卖" : "挂买";
  return signedCell(row.maker, side);
}

/** The name of the outcome a buy row is about, as the market's Predict page has it. */
const buyNameOf = (row) => outcomesOf(row, "predict")[row.outcome === "first" ? 0 : 1];

/** Straight to the market's Predict page, without opening the drawer. */
const predictLink = (row) =>
  h(
    "a",
    {
      class: "row-link",
      href: venueUrl(row, "predict"),
      target: "_blank",
      rel: "noopener noreferrer",
      title: "在 Predict 打开这个市场（新标签页，不打开详情）",
      "aria-label": "在 Predict 打开",
      onclick: (event) => event.stopPropagation(),
      onkeydown: (event) => event.stopPropagation(),
    },
    "↗",
  );

/** The outcome a buy row is about, and what it goes by on its Predict page. */
function buyWhatCell(row) {
  const label = predictLabelOf(row);
  return [
    h("div", { class: "leg" }, venueKey("predict"), "Predict 买 ", h("b", null, buyNameOf(row)), " ", predictLink(row)),
    label ? h("span", { class: "cell-sub", title: "Predict 事件页上，这个市场那一行的名字" }, `页面上「${label}」那一行`) : null,
  ];
}

/** What the budget pays a share on Predict, fee included, and how deep it reaches. */
function buyPriceCell(row) {
  const q = row.quote;
  const sub = q.levels > 1 ? `吃 ${q.levels} 档，最高 ${cents(q.worst)}` : `卖一 ${cents(q.best)}`;
  return h("span", { title: `Predict 卖一 ${cents(q.best)}，含手续费每份 ${cents(q.best_unit, 3)}` }, cents(q.avg), h("span", { class: "cell-sub" }, sub));
}

function buySharesCell(row) {
  const q = row.quote;
  if (q.filled) return [count(q.shares, q.shares < 100 ? 1 : 0), h("span", { class: "cell-sub" }, `花 ${usd(q.cost)}`)];
  // Short of the budget: the book holds no more, or only its top has been read.
  const why = row.depth_at == null ? `只读到第一档，${usd(q.cost)}` : `盘口只够 ${usd(q.cost)}`;
  return [count(q.shares, q.shares < 100 ? 1 : 0), h("span", { class: "cell-sub warn" }, `⚠ ${why}`)];
}

function buyPolyCell(row) {
  const poly = row.poly;
  // For a size, Polymarket's prices are what that many shares average there.
  const shares = data.min_shares;
  const quote = [cents(poly.bid), h("span", { class: "muted" }, " / "), cents(poly.ask)];
  // How far apart its prices are, and how much trades there: how far they can be trusted.
  const sub = `${shares > 0 ? `${count(shares)} 份均价` : `价差 ${cents(row.poly_width)}`} · 24h ${usdCompact(poly.volume24h)}`;
  const note = poly.top
    ? `Polymarket 第一档：买 ${cents(poly.top.bid)} / 卖 ${cents(poly.top.ask)}。\n这里是一次买卖 ${count(shares)} 份的平均价，每一档按吃到的份数加权。`
    : null;
  return h("span", { title: note }, quote, h("span", { class: "cell-sub" }, sub));
}

/** The server's clock as of the latest status: what the ages on the board are counted to. */
const serverNow = () => status?.now ?? data?.now ?? Date.now();

/** A time shown as an age, kept up with the clock by `refreshAges` between fetches of the list. */
const ageSpan = (at, prefix = "") => h("span", { class: "age", dataset: { at: String(at), prefix } }, `${prefix}${ago(serverNow() - at)}`);

/** Brings every age on the board up to the latest status, without drawing it again. */
function refreshAges() {
  for (const el of document.querySelectorAll("#pairs .age[data-at]")) {
    el.textContent = `${el.dataset.prefix ?? ""}${ago(serverNow() - Number(el.dataset.at))}`;
  }
}

/** How old the prices of a buy row are: the top of both books comes with each scan, what lies behind it from the kept books. */
function buyAgeCell(row) {
  const top = ageSpan(data.at);
  const deep = row.quote.levels > 1 || !row.quote.filled;
  if (!deep || row.depth_at == null || row.depth_at === data.at) return top;
  return [top, h("span", { class: "cell-sub", title: "按预算往下吃到的那几档，是这个时间读取的盘口" }, ageSpan(row.depth_at, "深度 "))];
}

/** What can be bought at the least discount; a floor where only the top of Predict's book is known. */
function buyRoomCell(row) {
  const room = row.quote.room;
  const topOnly = row.depth_at == null;
  return h(
    "span",
    { title: topOnly ? "只读到 Predict 第一档：后台盘口读全以后可能更多" : null },
    `${topOnly ? "≥ " : ""}${usd(room.cost)}`,
    h("span", { class: "cell-sub" }, `${count(room.shares)} 份${topOnly ? " · 只算第一档" : ""}`),
  );
}

/** A buy in one line, for narrow screens where the table becomes a stack of cards. */
function buySummary(row) {
  const q = row.quote;
  const anchor = data.min_shares > 0 ? `${count(data.min_shares)} 份均价` : ANCHORS[data.anchor ?? filters.anchor];
  const label = predictLabelOf(row);
  return h(
    "div",
    { class: "card-summary" },
    h("b", null, `买「${buyNameOf(row)}」`),
    ` · Predict ${cents(q.avg)} · Poly ${anchor} ${cents(q.reference)} · `,
    // The link stays on the line of the figure before it.
    h(
      "span",
      { class: "nowrap" },
      h("span", { class: q.discount > 0 ? "pos" : "neg" }, `${q.discount > 0 ? "便宜" : "贵"} ${cents(Math.abs(q.discount))}`),
      " ",
      predictLink(row),
    ),
    label ? h("span", { class: "cell-sub" }, `Predict 页面上「${label}」那一行`) : null,
  );
}

const COLUMNS = {
  predictQuotes: { card: "Predict 买 / 卖", label: "Predict", sub: "买 / 卖", venue: "predict", cell: (r) => quotesCell(r.predict) },
  polyQuotes: { card: "Polymarket 买 / 卖", label: "Polymarket", sub: "买 / 卖", venue: "poly", cell: (r) => quotesCell(r.poly) },
  plan: { label: "做法", sub: "各买一份，到期合计兑付 $1", left: true, cell: planCell },
  net: { label: "净价差", sub: "每份，扣费后", sort: "net", cell: (r) => signedCell(r.edge?.net) },
  cost: {
    label: "可成交本金",
    sub: "按盘口深度",
    sort: "cost",
    cell: (r) => (r.depth ? [usd(r.depth.cost), h("span", { class: "cell-sub" }, `${count(r.depth.shares)} 份`)] : none()),
  },
  profit: { label: "可锁定利润", sort: "profit", cell: (r) => (r.depth ? text(usd(r.depth.profit), "pos") : none()) },
  roi: { label: "收益率", sort: "roi", cell: (r) => pct(r.depth?.roi) },
  apy: { label: "年化", sort: "apy", cell: (r) => pct(r.depth?.apy) },
  days: { label: "到期", sort: "days", ascending: true, cell: (r) => daysLeft(r.days) },
  bidMax: { label: "挂买保本价", sub: "Predict 买单不高于", cell: (r) => hedgeCell(r, "buy") },
  askMin: { label: "挂卖保本价", sub: "Predict 卖单不低于", cell: (r) => hedgeCell(r, "sell") },
  maker: { label: "挂单空间", sub: "按现最优价挂单", sort: "maker", cell: makerCell },
  predictVolume: { card: "Predict 24h 成交额", label: "Predict 24h", sub: "成交额", sort: "predict_volume", cell: (r) => usdWhole(r.predict.volume24h) },
  predictLiquidity: { card: "Predict 流动性", label: "Predict", sub: "流动性", sort: "predict_liquidity", cell: (r) => usdWhole(r.predict.liquidity) },
  polyLiquidity: { card: "Polymarket 流动性", label: "Polymarket", sub: "流动性", sort: "poly_liquidity", cell: (r) => usdWhole(r.poly.liquidity) },
  reward: { label: "积分 PP/时", sub: "挂单奖励 · 计分条件", sort: "reward", cell: rewardCell },
  predictMid: { card: "Predict 中间价", label: "Predict", sub: "中间价", venue: "predict", cell: (r) => cents(r.predict.mid) },
  polyMid: { card: "Polymarket 中间价", label: "Polymarket", sub: "中间价", venue: "poly", cell: (r) => cents(r.poly.mid) },
  gap: { label: "中间价差", sub: "Predict − Polymarket", sort: "gap", cell: (r) => text(signedCents(r.gap), r.gap == null ? "muted" : "") },
  width: { label: "买卖价差", sub: "卖一 − 买一", sort: "width", ascending: true, cell: (r) => cents(r.width) },
  // On a narrow screen a buy row leads with a one-line summary: these cells say it again.
  buyWhat: { label: "买什么", sub: "只买这一边", left: true, narrow: false, cell: buyWhatCell },
  buyPrice: { label: "Predict 含费均价", sub: "按预算吃单", venue: "predict", sort: "avg", ascending: true, cell: buyPriceCell },
  buyShares: { label: "可买份数", sub: "按预算", cell: buySharesCell },
  buyPoly: { card: "Polymarket 买 / 卖", label: "Polymarket", sub: "同一结果 买 / 卖", venue: "poly", sort: "poly_width", ascending: true, cell: buyPolyCell },
  buyDiscount: { label: "折价", sub: "每份，比参考价便宜", sort: "discount", narrow: false, cell: (r) => signedCell(r.quote.discount, `参考 ${cents(r.quote.reference)}`) },
  buyRoi: {
    label: "折价率",
    sub: "折价 ÷ 均价",
    sort: "roi",
    cell: (r) => [pct(r.quote.roi), r.quote.apy == null ? null : h("span", { class: "cell-sub" }, `年化 ${pct(r.quote.apy)}`)],
  },
  buyRoom: { label: "折价内可买", sub: "每份折价不低于设定", sort: "room", cell: buyRoomCell },
  buyAge: { card: "报价时间", label: "报价时间", sub: "第一档 · 深度", cell: buyAgeCell },
};

const MODES = {
  taker: {
    sort: "profit",
    note: "两边同时吃单：在一边买 Yes、另一边买 No，成本合计低于 $1 的部分即锁定利润。默认按可锁定利润排序。",
    columns: ["predictQuotes", "polyQuotes", "plan", "net", "cost", "profit", "roi", "apy", "reward", "days"],
  },
  buy: {
    sort: "discount",
    note: () => {
      const budget = budgetOf();
      const how = budget > 0 ? `按预算 ${usdCompact(budget)} 沿 Predict 盘口吃单` : "只看 Predict 第一档";
      return `只在 Predict 买一个结果、不对冲：${how}，含手续费的均价比 Polymarket 上同一结果的${ANCHORS[filters.anchor]}便宜多少。这不是套利，结果不成立就亏掉本金。`;
    },
    columns: ["buyWhat", "buyPrice", "buyShares", "buyPoly", "buyDiscount", "buyRoi", "buyRoom", "buyAge", "days"],
  },
  maker: {
    sort: "predict_volume",
    note: "在 Predict 挂单（免手续费），成交后立刻去 Polymarket 吃单对冲。保本价以内的挂单成交即有利润；默认按 Predict 成交额排序。",
    columns: ["predictQuotes", "polyQuotes", "bidMax", "askMin", "maker", "predictVolume", "polyLiquidity", "reward", "days"],
  },
  gap: {
    sort: "gap",
    note: "两边中间价的差距，只看两边买卖报价都够紧的市场。有差距不等于能套利，是否可成交看净价差。",
    columns: ["predictMid", "polyMid", "gap", "net", "predictVolume", "polyLiquidity", "reward", "days"],
  },
  solo: {
    sort: "predict_volume",
    note: "只在 Predict 上有、没有标注 Polymarket 对应的市场。没有另一边可比，这里列出它自己的盘口、成交额和挂单积分。",
    columns: ["predictQuotes", "width", "predictVolume", "predictLiquidity", "reward"],
  },
};

const filters = readHash();
let limit = PAGE;
let status = null;
let data = null;
/** The mode `data` was fetched for: rows of one mode cannot be drawn with another's columns. */
let dataMode = null;
const titles = new Map();
let titlesKey = null;
/** The catalog the titles belong to: a new one drops those of markets that left it. */
let titlesVersion = null;
/** What the board on screen was fetched for: the request, the scan, the titles and books then. */
let dataKey = null;
let pollTimer = null;

const isSolo = () => filters.mode === "solo";
/** Buying one outcome outright on Predict. */
const isBuy = () => filters.mode === "buy";
/** The USD a buy is priced for: what the box says, or $100. */
const budgetOf = () => {
  const budget = Number.parseFloat(filters.budget);
  return Number.isFinite(budget) && budget >= 0 ? budget : 100;
};
/** A mode's description, which may depend on the filters. */
const noteOf = (mode) => (typeof mode.note === "function" ? mode.note() : mode.note);
/** The wallet lookup, which has no board of its own. */
const isTrace = () => filters.mode === "trace";
/** The size quotes are asked for, in shares; 0 for the plain top of each book. */
const sizing = () => {
  const shares = Number.parseFloat(filters.minShares);
  return status?.depth && shares > 0 ? shares : 0;
};
const sortKey = () => filters.sort || MODES[filters.mode].sort;

/** Filters live in the URL fragment, so a view can be bookmarked or shared. */
function readHash() {
  const params = new URLSearchParams(location.hash.slice(1));
  const result = { ...DEFAULTS };
  for (const [key, fallback] of Object.entries(DEFAULTS)) {
    if (!params.has(key)) continue;
    const raw = params.get(key);
    result[key] = typeof fallback === "boolean" ? raw === "1" : raw;
  }
  if (!(result.mode in MODES) && result.mode !== "trace") result.mode = DEFAULTS.mode;
  // A pasted wallet in a link opens the lookup.
  if (result.address && !params.has("mode")) result.mode = "trace";
  // A link that gives day bounds without saying so means a custom range.
  if (!params.has("horizon") && (result.minDays || result.maxDays)) result.horizon = "custom";
  // A hand-edited link may name a choice the menus do not offer.
  for (const key of ["matches", "horizon", "anchor", "outcome"]) {
    if (![...$(INPUTS[key]).options].some((option) => option.value === result[key])) result[key] = DEFAULTS[key];
  }
  return result;
}

function writeHash() {
  const params = new URLSearchParams();
  for (const [key, fallback] of Object.entries(DEFAULTS)) {
    if (filters[key] === fallback) continue;
    params.set(key, typeof fallback === "boolean" ? (filters[key] ? "1" : "0") : filters[key]);
  }
  const hash = params.toString();
  history.replaceState(null, "", hash ? `#${hash}` : location.pathname + location.search);
}

// ── API ────────────────────────────────────────────────────────────────────

async function getJSON(url) {
  const response = await fetch(url, { headers: { accept: "application/json" } });
  const body = await response.json().catch(() => null);
  if (!response.ok) throw new Error(body?.error ?? `HTTP ${response.status}`);
  return body;
}

/** The request for the current view: its path and query. */
function listRequest() {
  const params = new URLSearchParams({ sort: sortKey(), order: filters.order, limit: String(limit), lang: language() });
  const number = (key, name, scale = 1) => {
    const value = Number.parseFloat(filters[key]);
    if (Number.isFinite(value)) params.set(name, String(value * scale));
  };
  if (filters.q.trim()) params.set("q", filters.q.trim());
  if (filters.groups) params.set("groups", filters.groups);
  if (filters.resolving) params.set("resolving", "1");
  if (sizing() > 0) params.set("min_shares", String(sizing()));
  const horizon = () => {
    params.set("matches", filters.matches);
    if (filters.horizon === "custom") {
      number("minDays", "min_days");
      number("maxDays", "max_days");
    } else if (filters.horizon === "le7") {
      params.set("max_days", "7");
    } else if (filters.horizon !== "any") {
      params.set("min_days", filters.horizon);
    }
  };

  if (isBuy()) {
    horizon();
    params.set("budget", String(budgetOf()));
    params.set("anchor", filters.anchor);
    if (filters.outcome !== "both") params.set("outcome", filters.outcome);
    number("minDiscount", "min_discount", 0.01);
    number("minApy", "min_apy", 0.01);
    number("minRoom", "min_room");
    number("polyWidth", "max_poly_width", 0.01);
    number("minPrice", "min_price", 0.01);
    number("maxPrice", "max_price", 0.01);
    number("minPolyVolume", "min_poly_volume");
    if (filters.byIndex) params.set("by_index", "1");
    return `/api/buys?${params}`;
  }

  if (filters.twoSided) params.set("two_sided", "1");
  if (filters.rewarded) params.set("rewarded", "1");
  number("minReward", "min_reward");

  if (isSolo()) {
    number("minVolume", "min_predict_volume");
    number("soloWidth", "max_width", 0.01);
    if (filters.rounds) params.set("rounds", "1");
    return `/api/solo?${params}`;
  }

  params.set("points", "1");
  horizon();
  if (filters.mode === "taker") {
    number("minProfit", "min_profit");
    number("minApy", "min_apy", 0.01);
  } else {
    number("minVolume", "min_predict_volume");
    number("minLiquidity", "min_poly_liquidity");
  }
  if (filters.mode === "maker") number("minMaker", "min_maker", 0.01);
  if (filters.mode === "gap") number("maxWidth", "max_width", 0.01);
  if (filters.crossed) params.set("crossed", "1");
  return `/api/pairs?${params}`;
}

/** Counts rounds of `refresh`, so that a late answer to an earlier one is dropped. */
let round = 0;

/** One round: status first, then the board if there are prices to show. */
async function refresh() {
  clearTimeout(pollTimer);
  const mine = ++round;
  let delay = 5000;
  try {
    const answer = await getJSON("/api/status");
    if (mine !== round) return;
    status = answer;
    renderStatus();
    refreshAges();
    traceStatus(status);
    if (isTrace()) {
      // The lookup asks for its own data; the board waits until it is shown again.
      delay = status.scan_interval_secs * 1000;
    } else if (status.prices) {
      const request = listRequest();
      // The same request, made after the same scan, with the same titles and
      // books on hand, gets the same answer: the one on screen.
      const key = [request, status.prices.at, status.translations?.markets ?? 0, status.depth?.books ?? 0].join("|");
      if (!(data && dataMode === filters.mode && key === dataKey)) {
        const body = await getJSON(request);
        if (mine !== round) return;
        // Filters changed while this was in flight: their own request is about to go out.
        if (request === listRequest()) {
          [data, dataMode, dataKey] = [body, filters.mode, key];
          renderBoard();
        }
      } else {
        // A filter changed and changed back: the board on screen is still the answer.
        undim();
      }
      // Come back just after the next scan is due.
      const scan = status.scan_interval_secs * 1000;
      const next = status.prices.at + scan + status.prices.took_ms + 1200 - status.now;
      delay = Math.min(Math.max(next, 2500), scan);
    } else if (!data) {
      renderNoData();
    }
    loadTitles();
    refreshDrawer();
  } catch (error) {
    if (mine !== round) return;
    renderOffline(error);
  }
  if (!document.hidden) pollTimer = setTimeout(refresh, delay);
}

/**
 * Titles for the chart's tooltips. They change with the catalog, with the reader's
 * language, and as translations arrive (asked for again every few hundred).
 */
async function loadTitles() {
  const version = status?.catalog?.built_at;
  if (!version) return;
  const translated = language() === "zh" ? Math.floor((status.translations?.markets ?? 0) / 300) : 0;
  const key = `${version}:${language()}:${translated}`;
  if (key === titlesKey) return;
  titlesKey = key;
  try {
    const body = await getJSON(`/api/titles?lang=${language()}&v=${encodeURIComponent(key)}`);
    // A new catalog: markets that have left it take their titles with them.
    if (version !== titlesVersion) titles.clear();
    titlesVersion = version;
    for (const [id, title] of Object.entries(body.titles)) titles.set(Number(id), title);
  } catch {
    titlesKey = null;
  }
}

// ── status and notices ─────────────────────────────────────────────────────

function setStatus(state, label) {
  $("#status").dataset.state = state;
  $("#status-text").textContent = label;
}

function renderOffline(error) {
  setStatus("error", "连接不上服务");
  showNotice("critical", "⚠", "连接不上服务", [`请求失败：${error.message}。页面会自动重试。`]);
}

function showNotice(tone, glyph, title, body) {
  const notice = $("#notice");
  notice.hidden = false;
  notice.dataset.tone = tone;
  notice.replaceChildren(h("span", { class: "glyph", "aria-hidden": "true" }, glyph), h("h2", null, title), h("div", { class: "body" }, body));
}

function renderStatus() {
  const s = status;
  const age = s.prices ? s.now - s.prices.at : null;
  const testnet = s.network === "testnet" ? "测试网 · " : "";
  if (s.state === "ok") setStatus("ok", `${testnet}实时 · ${ago(age)}更新`);
  else if (s.state === "stale") setStatus("stale", `${testnet}数据延迟 · ${ago(age)}更新`);
  else if (s.state === "loading") setStatus("loading", "正在加载市场…");
  else setStatus("error", s.state === "needs_key" ? "未配置 API Key" : "API Key 无效");
  // Without translations (TRANSLATE_TITLES=false) there is no language to choose.
  $("#lang").hidden = !s.translations;
  // Quotes by size need the order books a server may be set not to keep.
  $("#f-min-shares-field").hidden = !s.depth;
  renderBuild(s.build);

  const errors = [s.errors.catalog, s.errors.prices].filter(Boolean);
  const code = (value) => h("code", null, value);
  if (s.state === "needs_key") {
    showNotice("warning", "🔑", "还没有配置 Predict 的 API Key", [
      "Predict 主网的每个请求都需要 API Key，现在服务没有拿到，所以没有任何数据可扫。",
      h(
        "ol",
        null,
        h("li", null, "打开 developers.predict.fun，新建一个应用并生成 API Key（免费）。"),
        h("li", null, "在 Railway 项目的 Variables 里添加 ", code("PREDICT_API_KEY"), "，值为刚才的 Key。"),
        h("li", null, "Railway 会自动重新部署，约一分钟后这里就有数据了。"),
      ),
    ]);
  } else if (s.state === "unauthorized") {
    showNotice("critical", "⚠", "Predict 拒绝了当前的 API Key", [
      "请检查 ",
      code("PREDICT_API_KEY"),
      " 是否填对、有没有多余空格，或在 developers.predict.fun 重新生成一个。",
      errors.length ? h("div", null, `接口返回：${errors[0]}`) : null,
    ]);
  } else if (s.state === "loading") {
    const pages = s.catalog_pages ? `已读取 ${s.catalog_pages} 页市场列表。` : "";
    showNotice("info", "⏳", "正在加载两边的市场目录", [
      `首次启动需要翻完 Predict 的全部开放市场并逐个到 Polymarket 配对，大约一分钟。${pages}`,
      errors.length ? h("div", null, `最近一次错误：${errors[0]}`) : null,
    ]);
  } else if (errors.length) {
    showNotice("warning", "⚠", s.state === "stale" ? "行情刷新失败，显示的是旧数据" : "部分数据刷新失败", [errors.join("；")]);
  } else if (s.catalog && !s.catalog.complete) {
    showNotice("info", "⏳", "市场目录还在加载", [
      `已配对 ${count(s.catalog.pairs)} 个市场（已读取 ${s.catalog_pages ?? "若干"} 页），下面的数字会随加载继续增加。`,
    ]);
  } else if (s.network === "testnet") {
    showNotice("info", "ℹ", "当前连接的是 Predict 测试网", ["测试网的价格和深度不是真实市场，和 Polymarket 比出的价差没有交易意义，仅用于检查部署。"]);
  } else {
    $("#notice").hidden = true;
  }
}

/**
 * Which build is answering, at the foot of the page. A site that deploys from
 * a branch can lag behind it, and this is how to tell.
 */
function renderBuild(build) {
  const line = $("#build");
  line.hidden = !build;
  if (!build) return;
  const short = build.commit?.slice(0, 7);
  const commit = !short
    ? "未标注"
    : build.repository
      ? h("a", { href: "https://github.com/" + build.repository + "/commit/" + build.commit, target: "_blank", rel: "noopener noreferrer", title: "在 GitHub 上查看这次提交" }, short)
      : h("code", null, short);
  line.replaceChildren("当前版本 ", commit, " · 启动于 " + dateTime(build.started_at / 1000));
}

// ── board: figures, chart, table ───────────────────────────────────────────

const gapChart = new GapChart($("#gap-chart"), {
  onPick: (id) => openDrawer(id, "pair", titles.get(id)),
  titleOf: (id) => titles.get(id) ?? `市场 #${id}`,
});

function tile(label, value, hint) {
  return h("div", { class: "tile" }, h("div", { class: "label" }, label), h("div", { class: "value" }, value), h("div", { class: "hint", title: hint }, hint));
}

/** Headline figures of whatever the filters currently select. */
function renderTiles() {
  if (isTrace()) return;
  const summary = dataMode === filters.mode ? data?.summary : null;
  const catalog = status?.catalog;
  const figure = (value, format = count) => (summary ? format(value) : "—");
  if (isSolo()) {
    $("#kpis").replaceChildren(
      tile("Predict 独立市场", figure(summary?.matching), catalog ? `Predict 共开放 ${count(catalog.predict_open)} 个市场` : "Polymarket 上没有对应的市场"),
      tile("有买卖报价", figure(summary?.two_sided), "买一和卖一都有挂单"),
      tile("24h 成交额合计", figure(summary?.volume24h, usdCompact), "符合筛选的市场相加"),
      tile("流动性合计", figure(summary?.liquidity, usdCompact), "盘口挂单总额"),
      tile("积分已激活", figure(summary?.rewarded), summary ? `合计 ${count(summary.reward_rate)} PP/时` : "奖励期正在进行的市场"),
    );
    return;
  }
  if (isBuy()) {
    const anchor = `Polymarket ${ANCHORS[filters.anchor]}`;
    const budget = budgetOf();
    $("#kpis").replaceChildren(
      tile("更便宜的结果", figure(summary?.matching), summary ? `${count(summary.markets)} 个市场 · 含费比 ${anchor} 便宜` : `含费比 ${anchor} 便宜`),
      tile("最大折价", summary?.best_discount != null ? signedCents(summary.best_discount) : "—", `每份，相对 ${anchor}`),
      tile("按预算可省合计", figure(summary?.value, usdCompact), budget > 0 ? `每个结果各买 ${usdCompact(budget)}，按参考价算` : "每个结果只买第一档，按参考价算"),
      tile("折价内可买合计", figure(summary?.room, usdCompact), "每份折价都不低于设定值时的盘口容量"),
      tile("盘口不够预算", figure(summary?.short), budget > 0 ? `Predict 上买不满 ${usdCompact(budget)} 的结果` : "只看第一档时不适用"),
    );
    return;
  }
  const matchingTile = () =>
    tile("符合筛选的市场", figure(summary?.matching), catalog ? `双边报价 ${count(summary?.two_sided)} · 全部配对 ${count(catalog.pairs)}` : "两边都在交易的同一问题");
  const pointsTile = () => tile("积分已激活的市场", figure(summary?.rewarded), summary ? `合计 ${count(summary.reward_rate)} PP/时` : "奖励期正在进行的市场");
  if (filters.mode === "maker") {
    $("#kpis").replaceChildren(
      tile("双边报价、有挂单空间", figure(summary?.makers), "两边都有买卖报价：按现最优价挂单、成交后对冲还有赚"),
      tile("最大挂单空间", summary?.best_maker != null ? signedCents(summary.best_maker) : "—", "每份，只算两边都有买卖报价的市场"),
      tile("Predict 24h 成交额", figure(summary?.predict_volume, usdCompact), "符合筛选的市场相加：挂单能不能成交看它"),
      pointsTile(),
      matchingTile(),
    );
    return;
  }
  if (filters.mode === "gap") {
    $("#kpis").replaceChildren(
      matchingTile(),
      tile("最大中间价差", summary?.best_gap != null ? signedCents(summary.best_gap) : "—", "Predict − Polymarket，正数是 Predict 更贵"),
      tile("Predict 偏高 / 偏低", summary ? `${count(summary.predict_above)} / ${count(summary.predict_below)}` : "—", "中间价比 Polymarket 高 / 低的市场"),
      tile("扣费后可套利", figure(summary?.crossed), "盘口价扣掉手续费仍有正价差"),
      pointsTile(),
    );
    return;
  }
  const floor = status ? usd(status.min_counted_profit).replace(".00", "") : "$1";
  const yieldOnCapital = summary && summary.capital > 0 ? summary.profit / summary.capital : null;
  $("#kpis").replaceChildren(
    tile("可锁定机会", figure(summary?.arbs), `扣费后利润 ≥ ${floor} 的市场`),
    tile("可锁定利润合计", figure(summary?.profit, usdCompact), "把这些机会按盘口深度全部吃完"),
    tile("需占用本金", figure(summary?.capital, usdCompact), yieldOnCapital == null ? "锁到各市场结算" : `整体收益率 ${pct(yieldOnCapital)}，锁到结算`),
    tile("最高年化", summary?.best_apy != null ? pct(summary.best_apy) : "—", "上述机会中，按到期日折算"),
    // Someone filtering by points is counting points markets, and what they pay together.
    wantsPoints() ? pointsTile() : matchingTile(),
  );
}

/** Whether the filters ask for Predict Points: only rewarded markets, or a least rate. */
const wantsPoints = () => filters.rewarded || Number.parseFloat(filters.minReward) > 0;

/**
 * What the view leaves out although it passes every other filter, and how to
 * bring it back: single fixtures among the pairs, up/down rounds among the rest.
 */
function hiddenNotes(summary) {
  if (isSolo()) {
    if (!(summary.hidden_rounds > 0)) return [];
    return [{ text: `另有 ${count(summary.hidden_rounds)} 个涨跌轮次没有显示`, label: "显示", action: change({ rounds: true }) }];
  }
  const notes = [];
  if (summary.hidden_matches > 0) {
    const what = filters.matches === "pregame" ? "进行中的比赛盘" : "比赛盘";
    notes.push({ text: `另有 ${count(summary.hidden_matches)} 个${what}被隐藏`, label: "显示", action: change({ matches: "all" }) });
  }
  if (summary.hidden_by_index > 0) {
    notes.push({ text: `另有 ${count(summary.hidden_by_index)} 个结果名称只能按顺序对应的被隐藏`, label: "显示", action: change({ byIndex: true }) });
  }
  return notes;
}

/** A click handler that changes some filters and fetches again. */
const change = (changes) => () => {
  Object.assign(filters, changes);
  onFiltersChanged();
};

/** Every filter at its widest, so that nothing but the search decides what is listed. */
const WIDEST = { matches: "all", resolving: true, rounds: true, minMaker: "", maxWidth: "", byIndex: true, polyWidth: "", minDiscount: "-100" };

/**
 * What the search found that the other filters keep off the list, and a way to
 * list it all. Takes the place of the note above while a search is on: what it
 * found includes whatever that note would count.
 */
function searchNote() {
  // A market can be listed once for each outcome to buy: count markets.
  const keptOut = (data.found ?? 0) - (data.listed ?? data.total);
  if (!(keptOut > 0)) return null;
  const keep = { mode: filters.mode, q: filters.q, minShares: filters.minShares, budget: filters.budget, anchor: filters.anchor };
  const everything = change({ ...DEFAULTS, ...WIDEST, ...keep });
  return { text: `这个搜索共找到 ${count(data.found)} 个，另外 ${count(keptOut)} 个被其他筛选条件挡住`, label: "全部显示", action: everything };
}

/** Where else the same search finds something: the other kind of market. */
function elsewhereNote() {
  if (!(data.elsewhere > 0)) return null;
  const go = (mode) => change({ mode, sort: "", order: "desc" });
  return isSolo()
    ? { text: `配对市场里还有 ${count(data.elsewhere)} 个符合搜索`, label: "去看", action: go("taker") }
    : { text: `「Predict 独立」里还有 ${count(data.elsewhere)} 个符合搜索`, label: "去看", action: go("solo") };
}

/** Whether the search box holds a link to one of the venues. */
const searchesByLink = () => /(predict\.fun|polymarket\.com)\//i.test(filters.q);

/** The board, dimmed while new figures are on their way, back to full strength. */
const undim = () => {
  for (const el of [$("#gap-chart"), $("#pairs"), $("#kpis")]) el.classList.remove("refetching");
};

function renderBoard() {
  if (isTrace()) return;
  undim();
  renderTiles();
  if (!isSolo() && !isBuy()) {
    const points = data.points;
    const arbs = points.filter((p) => p[3] != null && p[3] > 0).length;
    gapChart.setPoints(points, "当前筛选下没有两边报价都够紧的市场");
    $("#gap-legend").replaceChildren(
      h("span", null, h("i", { class: "key good" }), `扣费后可套利 ${count(arbs)}`),
      h("span", null, h("i", { class: "key" }), `其他 ${count(points.length - arbs)}`),
    );
  }
  renderTable();
}

/** Before the first scan there is nothing to plot or list; say so instead of drawing empty frames. */
function renderNoData() {
  if (isTrace()) return;
  const waiting = status.state === "loading" ? "正在加载市场，马上就有数据…" : "还没有行情数据，原因见页面顶部的提示";
  renderTiles();
  gapChart.setPoints([], waiting);
  $("#gap-legend").replaceChildren();
  $("#table-sub").textContent = noteOf(MODES[filters.mode]);
  $("#pairs thead").replaceChildren();
  $("#pairs tbody").replaceChildren(h("tr", { class: "empty-row" }, h("td", null, waiting)));
  $("#table-count").textContent = "";
  $("#more").hidden = true;
}

function headerCell(key) {
  const column = COLUMNS[key];
  const label = [column.venue ? [venueKey(column.venue), " "] : null, column.label];
  const sub = column.sub ? h("span", { class: "th-sub" }, column.sub) : null;
  if (!column.sort) return h("th", { scope: "col", class: column.left ? "left" : null }, label, sub);
  const active = sortKey() === column.sort;
  const arrow = active ? (filters.order === "asc" ? " ↑" : " ↓") : "";
  const sortBy = () => {
    filters.order = active ? (filters.order === "asc" ? "desc" : "asc") : column.ascending ? "asc" : "desc";
    filters.sort = column.sort === MODES[filters.mode].sort ? "" : column.sort;
    onFiltersChanged();
  };
  return h(
    "th",
    { scope: "col", "aria-sort": active ? (filters.order === "asc" ? "ascending" : "descending") : null },
    h("button", { type: "button", onclick: sortBy, title: "点击排序" }, label, arrow),
    sub,
  );
}

function marketCell(row) {
  // The wording not shown is one hover away, for checking against the venue's own page.
  const title = h("div", { class: "title", lang: isTranslated(row) ? "zh" : "en", title: otherTitleOf(row) ?? row.title }, titleOf(row));
  // Points have a column of their own here, so the tags leave them out.
  const tags = h("div", { class: "tags" }, tagsOf(row, { points: false }));
  return h("td", { class: "market" }, title, tags, isBuy() && row.quote ? buySummary(row) : null);
}

/** Why the list is empty, as far as this page can tell. */
function emptyMessage() {
  // The search found something that is not on this list: the footer says where.
  if (data.found > 0) return `搜到了 ${count(data.found)} 个市场，但都被其他筛选条件挡住了。点表格下方的「全部显示」。`;
  if (data.elsewhere > 0) return "这个视图里没有符合搜索的市场，另一个视图里有，见表格下方。";
  // A search in Chinese only finds markets whose Chinese title has been fetched.
  const waiting = status?.translations?.waiting ?? 0;
  if (waiting > 0 && /[^\x00-\x7f]/.test(filters.q)) {
    return `暂时没有搜到。中文标题还在抓取（还剩 ${count(waiting)} 个事件），抓到后这里会自动出现；也可以先用英文搜索。`;
  }
  if (searchesByLink()) return "没有找到这个网址对应的市场：它可能已经结束、还没有开放交易，或者这不是某个市场或事件的页面。";
  if (isBuy() && data.nearest) return nearestNote(data.nearest);
  return "没有符合当前筛选的市场。放宽条件或点「重置筛选」试试。";
}

/** Of what the least discount kept off an empty list of buys, the outcome that came closest. */
function nearestNote(row) {
  const q = row.quote;
  const threshold = data.min_discount;
  const anchor = data.min_shares > 0 ? `${count(data.min_shares)} 份均价` : ANCHORS[data.anchor ?? filters.anchor];
  // Polymarket's price less Predict's best offer, before the fee and the walk down its book.
  const listed = row.predict.ask == null ? null : q.reference - row.predict.ask;
  const facts = [
    listed == null ? null : `挂牌价差 ${signedCents(listed)}`,
    `${budgetOf() > 0 ? `按预算 ${usdCompact(budgetOf())} ` : ""}含费折价 ${signedCents(q.discount)}`,
  ].filter(Boolean);
  const verdict = threshold == null ? "还没有比 Polymarket 便宜" : `低于你的 ${cents(threshold)} 门槛`;
  const open = () => openDrawer(row.id, "pair", titleOf(row), null, { outcome: row.outcome });
  return [
    `没有符合当前筛选的结果。按折价最接近的是「${titleOf(row)}」买「${buyNameOf(row)}」：比 Polymarket ${anchor} ${cents(q.reference)}，${facts.join("，")}，${verdict}。`,
    " ",
    h("button", { type: "button", class: "link-btn", onclick: open }, "打开看看"),
  ];
}

function renderTable() {
  if (isTrace()) return;
  const mode = MODES[filters.mode];
  const sized = dataMode === filters.mode && data.min_shares > 0;
  const note = noteOf(mode);
  const sizedNote = isBuy()
    ? `Polymarket 的参考价是一次买卖 ${count(data.min_shares)} 份的平均价（每一档按吃到的份数加权），不是第一档。`
    : `报价按一次至少成交 ${count(data.min_shares)} 份计算，不够量的零碎挂单不算。`;
  $("#table-sub").textContent = sized ? `${note} ${sizedNote}` : note;
  $("#pairs thead").replaceChildren(h("tr", null, h("th", { scope: "col" }, "市场"), mode.columns.map(headerCell)));
  // While a new view's rows are on their way, the old view's cannot fill these columns.
  const rows = dataMode === filters.mode ? data.rows : [];
  const kind = isSolo() ? "solo" : "pair";
  const body = rows.map((row) => {
    // A buy opens on the outcome it is about.
    const open = () => openDrawer(row.id, kind, titleOf(row), null, { outcome: row.outcome });
    const onKey = (event) => {
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      open();
    };
    return h(
      "tr",
      { tabindex: 0, dataset: { id: row.id }, "aria-selected": openMarket() === row.id ? "true" : null, onclick: open, onkeydown: onKey },
      marketCell(row),
      mode.columns.map((key) => {
        const column = COLUMNS[key];
        const cls = [column.left ? "left" : null, column.narrow === false ? "wide-only" : null].filter(Boolean).join(" ");
        return h("td", { class: cls || null, dataset: { label: column.card ?? column.label } }, column.cell(row));
      }),
    );
  });
  const message = dataMode === filters.mode ? emptyMessage() : "正在读取…";
  const empty = h("tr", { class: "empty-row" }, h("td", { colspan: mode.columns.length + 1 }, message));
  $("#pairs tbody").replaceChildren(...(body.length ? body : [empty]));

  const current = dataMode === filters.mode;
  const total = current ? data.total : 0;
  const summary = current ? data.summary : null;
  const notes = [
    isBuy() && summary
      ? `共 ${count(total)} 个结果符合筛选（${count(summary.markets)} 个市场），显示前 ${count(rows.length)} 个`
      : `共 ${count(total)} 个市场符合筛选，显示前 ${count(rows.length)} 个`,
  ];
  if (summary?.rewarded > 0 && !wantsPoints()) notes.push(`其中 ${count(summary.rewarded)} 个积分已激活，合计 ${count(summary.reward_rate)} PP/时`);
  // Titles the server is about to fetch; those Predict has no translation for stay in English.
  if (language() === "zh" && rows.length > 0 && data.titles_pending > 0) notes.push("部分中文标题还在抓取，稍后自动补上");
  // Quotes by size, and buys past the top of the book, come from order books read in
  // the background, a few thousand a minute.
  const depth = status?.depth;
  const reading = depth && depth.books < depth.wanted * 0.98 ? `盘口还在读取（${count(depth.books)} / ${count(depth.wanted)}）` : null;
  if (isBuy() && current && rows.length > 0) {
    if (!depth) notes.push("这个服务没有在后台读取完整盘口：可买量只按 Predict 第一档算，标「≥」");
    else if (reading) notes.push(`${reading}，没读到的结果只按 Predict 第一档估算，可买量标「≥」`);
  } else if (sized && reading) {
    notes.push(`${reading}，没读到的市场暂时没有按份额的报价`);
  }
  const footer = [notes.join(" · ")];
  // What is not on the list although it might be looked for, each with a way to get to it.
  const search = current && summary ? searchNote() : null;
  const pointers = current && summary ? [...(search ? [search] : hiddenNotes(summary)), elsewhereNote()] : [];
  for (const pointer of pointers.filter(Boolean)) {
    footer.push(` · ${pointer.text} `, h("button", { type: "button", class: "link-btn", onclick: pointer.action }, pointer.label));
  }
  $("#table-count").replaceChildren(...footer);
  $("#more").hidden = rows.length >= total || limit >= MAX_ROWS;
}

// ── filter controls ────────────────────────────────────────────────────────

const refetch = debounce(() => refresh(), 250);
/** A wallet address: 0x and 40 hex digits. */
const WALLET = /(^|[^0-9a-z])0x[0-9a-f]{40}([^0-9a-z]|$)/i;

function onFiltersChanged() {
  limit = PAGE;
  writeHash();
  syncFilterControls();
  if (isTrace()) {
    showTrace();
    return;
  }
  // Hold the current render, dimmed, until the new slice arrives.
  for (const el of [$("#gap-chart"), $("#pairs"), $("#kpis")]) el.classList.add("refetching");
  if (data) {
    renderTiles();
    renderTable();
  }
  refetch();
}

/** Filter names by the id of their control. */
const KEY_OF = Object.fromEntries([...Object.entries(INPUTS), ...Object.entries(CHECKS)].map(([key, selector]) => [selector.slice(1), key]));

/** Whether the less used filters are shown: kept between visits, folded away by default. */
let moreFilters = false;
try {
  moreFilters = localStorage.getItem("filters.more") === "1";
} catch {
  // Private browsing: folded away each visit.
}

/** How many of the folded filters that apply to this view are set to something other than their default. */
function setAdvanced() {
  let set = 0;
  for (const group of document.querySelectorAll(".filters [data-advanced]")) {
    if (group.hidden) continue;
    for (const control of group.querySelectorAll("input, select")) {
      const key = KEY_OF[control.id];
      if (key && !control.closest("[hidden]") && filters[key] !== DEFAULTS[key]) set += 1;
    }
  }
  return set;
}

function syncMoreFilters() {
  $(".filters").classList.toggle("collapsed", !moreFilters);
  const button = $("#f-more");
  const set = setAdvanced();
  button.setAttribute("aria-expanded", String(moreFilters));
  button.textContent = moreFilters ? "收起筛选" : set > 0 ? `更多筛选（已设 ${set} 项）` : "更多筛选";
}

function syncFilterControls() {
  document.body.dataset.mode = filters.mode;
  for (const button of $("#modes").children) button.setAttribute("aria-pressed", String(button.dataset.mode === filters.mode));
  for (const field of document.querySelectorAll("[data-modes]")) field.hidden = !field.dataset.modes.split(" ").includes(filters.mode);
  for (const field of document.querySelectorAll("[data-horizon]")) field.hidden = isSolo() || filters.horizon !== field.dataset.horizon;
  for (const [key, selector] of Object.entries(INPUTS)) {
    const input = $(selector);
    if (document.activeElement !== input) input.value = filters[key];
  }
  for (const [key, selector] of Object.entries(CHECKS)) $(selector).checked = filters[key];
  $("#f-two-sided-label").textContent = isSolo() ? "有买卖报价" : "两边都有买卖报价";
  $("#gap-card").hidden = isSolo() || isBuy();
  const chosen = filters.groups ? filters.groups.split(",") : [];
  $("#groups-btn").textContent = chosen.length ? `分类：${chosen.map((g) => GROUPS[g] ?? g).join("、")}` : "分类：全部";
  for (const box of $("#groups-pop").querySelectorAll("input")) box.checked = chosen.includes(box.value);
  syncMoreFilters();
}

function setupFilters() {
  $("#modes").addEventListener("click", (event) => {
    const mode = event.target.closest("button")?.dataset.mode;
    if (!mode || mode === filters.mode) return;
    Object.assign(filters, { mode, sort: "", order: "desc" });
    onFiltersChanged();
  });
  for (const [key, selector] of Object.entries(INPUTS)) {
    $(selector).addEventListener("input", (event) => {
      filters[key] = event.target.value;
      // A wallet, or a profile link, pasted into the search: look it up.
      if (key === "q" && WALLET.test(filters.q) && !/\/(market|event)\//i.test(filters.q)) {
        Object.assign(filters, { mode: "trace", address: filters.q.trim(), q: "" });
        event.target.value = "";
      }
      onFiltersChanged();
    });
  }
  for (const [key, selector] of Object.entries(CHECKS)) {
    $(selector).addEventListener("change", (event) => {
      filters[key] = event.target.checked;
      onFiltersChanged();
    });
  }

  const pop = $("#groups-pop");
  pop.replaceChildren(
    ...Object.entries(GROUPS).map(([value, label]) => h("label", { class: "check" }, h("input", { type: "checkbox", value }), label)),
  );
  pop.addEventListener("change", () => {
    filters.groups = [...pop.querySelectorAll("input:checked")].map((box) => box.value).join(",");
    onFiltersChanged();
  });
  const toggleMenu = (open) => {
    pop.hidden = !open;
    $("#groups-btn").setAttribute("aria-expanded", String(open));
  };
  $("#groups-btn").addEventListener("click", () => toggleMenu(pop.hidden));
  document.addEventListener("click", (event) => {
    if (!event.target.closest("#groups-menu")) toggleMenu(false);
  });
  $("#groups-menu").addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || pop.hidden) return;
    // Close the menu only; the same key would otherwise also close the drawer.
    event.stopPropagation();
    toggleMenu(false);
    $("#groups-btn").focus();
  });

  $("#f-more").addEventListener("click", () => {
    moreFilters = !moreFilters;
    try {
      localStorage.setItem("filters.more", moreFilters ? "1" : "0");
    } catch {
      // Private browsing: the choice lasts for this visit.
    }
    syncMoreFilters();
  });
  $("#f-reset").addEventListener("click", () => {
    Object.assign(filters, DEFAULTS, { mode: filters.mode });
    onFiltersChanged();
  });
  $("#more").addEventListener("click", () => {
    limit = Math.min(limit + PAGE, MAX_ROWS);
    refresh();
  });
  syncFilterControls();
}

// ── language and theme ─────────────────────────────────────────────────────

function syncLanguage() {
  for (const button of $("#lang").querySelectorAll("button")) button.setAttribute("aria-pressed", String(button.dataset.lang === language()));
}

$("#lang").addEventListener("click", (event) => {
  const next = event.target.closest("button")?.dataset.lang;
  if (!next || next === language()) return;
  setLanguage(next);
  syncLanguage();
  // What is on screen can be relabelled at once; the request also tells the
  // server which titles the reader is waiting for.
  if (data) renderTable();
  if (isTrace()) redrawTrace();
  refresh();
});

$("#theme-toggle").addEventListener("click", () => {
  const root = document.documentElement;
  const dark = root.dataset.theme ? root.dataset.theme === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
  root.dataset.theme = dark ? "light" : "dark";
  try {
    localStorage.setItem("theme", root.dataset.theme);
  } catch {
    // Private browsing: the choice just lasts for this visit.
  }
  gapChart.draw();
});
matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => gapChart.draw());

// Stop polling in a background tab; catch up at once when it is shown again.
document.addEventListener("visibilitychange", () => {
  if (document.hidden) clearTimeout(pollTimer);
  else refresh();
});

setupDrawer({
  getJSON,
  // The drawer quotes its live books for the size the list is quoted for.
  query: () => (sizing() > 0 ? `?min_shares=${sizing()}` : ""),
  // ...and starts its outright-buy sums from the list's settings.
  buySettings: () => {
    const discount = Number.parseFloat(filters.minDiscount);
    return { budget: budgetOf(), anchor: filters.anchor, minDiscount: Number.isFinite(discount) ? discount / 100 : 0 };
  },
  onToggle: () => {
    if (data) renderTable();
  },
  rowOf: (id) => $(`#pairs tbody tr[data-id="${CSS.escape(String(id))}"]`),
});
setupFilters();
setupTrace({ getJSON, openDrawer, filters, persist: writeHash });
if (isTrace()) showTrace();
syncLanguage();
renderTiles();
refresh();
