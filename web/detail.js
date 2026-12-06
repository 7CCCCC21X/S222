// The detail drawer: one market's live books, what they are worth, and its history.
// A pair shows both venues and the arbitrage between them; a Predict-only market
// shows its single book.

import { $, h, fill, cents, signedCents, usd, usdWhole, usdCompact, pct, count, daysLeft, ago, dateTime, dateTimeYear, clock, monthDay, niceTicks, timeTicks } from "./util.js";
import { SeriesChart, timeReadout } from "./charts.js";
import { GROUPS, VENUES, venueKey, venueUrl, titleOf, otherTitleOf, outcomesOf, tagsOf, rewardTerms, rewardState, rewardNext, passedOverNote, predictLabelOf } from "./labels.js";

const RANGES = { "1d": "1 天", "1w": "1 周", "1m": "1 月" };
/** Price levels shown on each side of a book. */
const BOOK_LEVELS = 8;
/** How often an open drawer reads its books again, in milliseconds. */
const DETAIL_EVERY = 5000;
/** Past this age, in milliseconds, the prices on show are marked as old. */
const STALE_AFTER = 20_000;
/** Polymarket's prices a buy can be measured against. */
const ANCHORS = { ask: "卖一", mid: "中间价", bid: "买一" };

const drawer = {
  id: null,
  kind: null,
  dir: null,
  range: "1d",
  detail: null,
  opener: null,
  parts: null,
  seriesKey: null,
  // Reading the books: the timer for the next read, a count that drops late
  // answers, when the latest read was asked for and when its answer came, and
  // why the last one failed, if it did.
  timer: null,
  seq: 0,
  requestedAt: 0,
  receivedAt: 0,
  failure: null,
  // The outright-buy sums: which outcome, the budget, the measure, the least discount.
  buy: null,
  buyFirst: false,
  // The outcome everything is shown in, books, quotes and history alike, and the
  // one the outright-buy sums are for: "first" or "second".
  view: "first",
  // The latest history, kept to be drawn in the other outcome without asking again.
  seriesBody: null,
  // A tick that keeps the age of the books on show current between reads.
  ticker: null,
  // Whether the outright-buy verdict on show was drawn from books then too old to trust.
  buyStale: null,
};
let getJSON = null;
let onToggle = () => {};
/** Finds the table row of a market, for returning focus to it. */
let rowOf = () => null;
/** The query the list's settings add to a detail request, such as the size to quote for. */
let detailQuery = () => "";
/** The list's outright-buy settings, which the drawer's sums start from. */
let buySettings = () => ({ budget: 100, anchor: "ask", minDiscount: 0 });

const endpoint = () => (drawer.kind === "solo" ? `/api/solo/${drawer.id}` : `/api/pairs/${drawer.id}`);

/** The id of the market the drawer shows, or `null` when it is closed. */
export const openMarket = () => drawer.id;

export function setupDrawer(options) {
  getJSON = options.getJSON;
  onToggle = options.onToggle;
  rowOf = options.rowOf;
  detailQuery = options.query;
  buySettings = options.buySettings ?? buySettings;
  $("#drawer-close").addEventListener("click", closeDrawer);
  $("#scrim").addEventListener("click", closeDrawer);
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") closeDrawer();
  });
}

/** While the drawer is open the page behind it takes no focus or clicks, as a modal dialog should. */
function setBackdropInert(inert) {
  for (const el of document.querySelectorAll("body > header, body > main")) el.inert = inert;
}

/**
 * Opens the drawer on a market. `kind` is `"pair"` or `"solo"`. `marks` are
 * trades to show on its price history, as `{ at, price, venue, title }` with
 * `at` in unix seconds and `price` in the market's first outcome. `outcome`
 * (`"first"` or `"second"`) opens on buying that outcome outright, first thing.
 */
export function openDrawer(id, kind, title, marks = null, { outcome = null } = {}) {
  drawer.opener = document.activeElement;
  clearTimeout(drawer.timer);
  Object.assign(drawer, { id, kind, dir: null, detail: null, parts: null, seriesKey: null, seriesBody: null, marks, failure: null, receivedAt: 0, buyStale: null });
  // Opened on buying one outcome, everything is shown in that outcome.
  Object.assign(drawer, { view: outcome ?? "first", buy: buySettings(), buyFirst: outcome != null });
  clearInterval(drawer.ticker);
  drawer.ticker = setInterval(renderFreshness, 1000);
  // Wide enough a window to hold the trades, where there are some.
  if (marks?.length) {
    const age = Date.now() / 1000 - Math.min(...marks.map((m) => m.at));
    drawer.range = age > 7 * 86_400 ? "1m" : age > 86_400 ? "1w" : "1d";
  }
  $("#drawer-title").textContent = title ?? `市场 #${id}`;
  $("#drawer-original").textContent = "";
  $("#drawer-tags").replaceChildren();
  $("#drawer-links").replaceChildren();
  $("#drawer-body").replaceChildren(h("p", { class: "muted" }, "正在读取实时盘口…"));
  $("#drawer").hidden = false;
  $("#scrim").hidden = false;
  setBackdropInert(true);
  $("#drawer-close").focus();
  onToggle();
  loadDetail();
}

export function closeDrawer() {
  if (drawer.id == null) return;
  const id = drawer.id;
  drawer.id = null;
  clearTimeout(drawer.timer);
  clearInterval(drawer.ticker);
  $("#drawer").hidden = true;
  $("#scrim").hidden = true;
  setBackdropInert(false);
  onToggle();
  // Focus goes back to where the reader was: the control that opened the drawer,
  // or the market's row when the table has been redrawn since.
  const opener = drawer.opener?.isConnected ? drawer.opener : rowOf(id);
  opener?.focus?.();
}

/**
 * Reads the open market's books again, unless that was just done. Called on
 * every refresh of the board; the drawer also reads them every few seconds.
 */
export function refreshDrawer() {
  if (drawer.id != null && Date.now() - drawer.requestedAt > 2000) loadDetail();
}

async function loadDetail() {
  clearTimeout(drawer.timer);
  const { id } = drawer;
  const seq = ++drawer.seq;
  drawer.requestedAt = Date.now();
  try {
    const detail = await getJSON(endpoint() + detailQuery());
    if (seq !== drawer.seq || drawer.id !== id) return;
    Object.assign(drawer, { detail, receivedAt: Date.now(), failure: null });
    render();
  } catch (error) {
    if (seq !== drawer.seq || drawer.id !== id) return;
    drawer.failure = error.message;
    // With nothing read yet there is nothing to keep showing.
    if (!drawer.detail) $("#drawer-body").replaceChildren(h("p", { class: "muted" }, `读取盘口失败：${error.message}。几秒后自动重试。`));
    else renderFreshness();
  }
  // In a background tab the board stops polling, and so does this; it catches up when shown.
  if (drawer.id === id && !document.hidden) drawer.timer = setTimeout(loadDetail, DETAIL_EVERY);
}

function render() {
  if (drawer.kind === "solo") renderSolo();
  else renderPair();
  renderFreshness();
  loadSeries();
}

/** How old the books on show are, as of now: their age when served, and since. */
const bookAge = () => drawer.detail.now - drawer.detail.at + (Date.now() - drawer.receivedAt);

/** Whether the books on show can no longer be trusted: the last read failed, or is long overdue. */
const isStale = () => drawer.failure != null || bookAge() > STALE_AFTER;

/** Reads the books again at once, as when a reader asks to. */
const readAgain = () => {
  drawer.requestedAt = 0;
  loadDetail();
};

/**
 * When the books on show were read, and whether they can still be trusted:
 * a refresh that failed, or one long overdue, leaves old prices on screen.
 */
function renderFreshness() {
  const { parts } = drawer;
  if (drawer.id == null || !parts?.freshness || !drawer.detail) return;
  const age = bookAge();
  const stale = isStale();
  parts.freshness.className = stale ? "freshness stale" : "freshness";
  fill(parts.freshness, 
    drawer.failure != null
      ? `⚠ 刷新失败：${drawer.failure}。下面是 ${ago(age)}读取的盘口，报价可能已过期，正在重试。`
      : stale
        ? `⚠ 报价已过期：下面是 ${ago(age)}读取的盘口。`
        : `实时盘口 · ${ago(age)}读取 · 每 ${DETAIL_EVERY / 1000} 秒刷新`,
    stale ? h("button", { type: "button", class: "link-btn", onclick: readAgain }, "重新读取") : null,
  );
  for (const el of [parts.quotes, parts.buyCard]) el?.classList.toggle("stale", stale);
  // The verdict of the outright-buy sums says itself whether its books can be trusted.
  if (drawer.kind !== "solo" && drawer.detail.buy && drawer.buyStale !== stale) renderBuy(parts);
}

// ── the outcome on show ────────────────────────────────────────────────────

/** `1 − price`, rounded so that binary floating point does not show. */
const complement = (price) => (price == null ? null : Math.round((1 - price) * 1e6) / 1e6);

/** A quote priced in the first outcome, seen from the second: its bids are the other's asks. */
function mirrorQuote(quote) {
  if (!quote) return quote;
  return {
    ...quote,
    bid: complement(quote.ask),
    bid_size: quote.ask_size,
    ask: complement(quote.bid),
    ask_size: quote.bid_size,
    mid: complement(quote.mid),
    top: quote.top ? mirrorQuote(quote.top) : quote.top,
  };
}

/** A book priced in the first outcome, seen from the second. */
const mirrorBook = (book) => ({
  bids: book.asks.map(([price, size]) => [complement(price), size]),
  asks: book.bids.map(([price, size]) => [complement(price), size]),
});

const viewIndex = () => (drawer.view === "second" ? 1 : 0);
const quoteInView = (quote) => (drawer.view === "second" ? mirrorQuote(quote) : quote);
const bookInView = (book) => (drawer.view === "second" ? mirrorBook(book) : book);

/** Shows everything in one outcome, and prices buying that one. */
function setView(outcome) {
  if (drawer.view === outcome) return;
  drawer.view = outcome;
  if (drawer.kind === "solo") renderSolo();
  else renderPair();
  renderSeries();
}

/** The picker of the outcome on show, named as the market names its outcomes. */
function renderViewPicker(seg, names) {
  fill(seg, 
    ...["first", "second"].map((outcome, i) =>
      h("button", { type: "button", "aria-pressed": String(drawer.view === outcome), onclick: () => setView(outcome) }, `看「${names[i]}」`),
    ),
  );
}

/** A card; a `sub` of "" leaves an empty line under the title, to be written later. */
const card = (title, sub, ...body) =>
  h("section", { class: "card" }, h("div", { class: "card-head" }, h("h2", null, title), sub != null ? h("p", { class: "sub" }, sub) : null), h("div", { class: "card-body" }, body));

const fact = (key, value) => h("div", null, h("span", { class: "k" }, key), h("span", { class: "v" }, value));

/** The Predict Points a market pays resting orders, and what earning them takes. */
function rewardFacts(market, label) {
  const { reward, reward_next: next } = market;
  const upcoming = next ? [fact("下一期积分", rewardNext(next))] : [];
  if (!reward) return [fact(label, "未激活（当前没有奖励期）"), ...upcoming];
  const terms = rewardTerms(reward);
  return [
    fact(label, `已激活 · ${count(reward.rate)} PP / 小时`),
    fact("本期积分截止", reward.ends == null ? "未注明" : dateTimeYear(reward.ends)),
    ...upcoming,
    fact("计分条件", `${terms ? `${terms}；` : ""}${rewardState(reward)}`),
  ];
}

function renderHeader(market, venues) {
  $("#drawer-title").textContent = titleOf(market);
  $("#drawer-original").textContent = otherTitleOf(market) ?? "";
  $("#drawer-tags").replaceChildren(...tagsOf(market));
  $("#drawer-links").replaceChildren(
    ...venues.map((venue) =>
      h("a", { class: "venue-link", href: venueUrl(market, venue), target: "_blank", rel: "noopener noreferrer" }, venueKey(venue), `在 ${VENUES[venue]} 打开 ↗`),
    ),
  );
}

/** The best bid and ask of one venue, with the sizes resting there. */
function quoteTile(venue, quote, outcome) {
  const shares = drawer.detail.min_shares;
  // Quoted for a size, the sizes are what rests down to the quoted level.
  const sizes = shares > 0 ? `到这一档累计：买 ${count(quote.bid_size)} 份 · 卖 ${count(quote.ask_size)} 份` : `买一 ${count(quote.bid_size)} 份 · 卖一 ${count(quote.ask_size)} 份`;
  const passedOver = quote.top
    ? h("div", { class: "meta num", title: passedOverNote(quote.top, shares) }, `第一档 ${cents(quote.top.bid)} / ${cents(quote.top.ask)} 不足 ${count(shares)} 份，已跳过`)
    : null;
  return h(
    "div",
    { class: "quote" },
    h("div", { class: "name" }, venueKey(venue), `${VENUES[venue]} · ${outcome}${shares > 0 ? ` · 按 ${count(shares)} 份` : ""}`),
    h("div", { class: "px num" }, cents(quote.bid), h("small", null, " 买 / "), cents(quote.ask), h("small", null, " 卖")),
    h("div", { class: "meta num" }, sizes),
    passedOver,
  );
}

/** One venue's book as a ladder: asks above the spread, bids below, with running totals. */
function bookLadder(venue, book, outcome) {
  const cumulative = (levels) => {
    let sum = 0;
    return levels.map(([price, size]) => ({ price, size, sum: (sum += size) }));
  };
  const asks = cumulative(book.asks.slice(0, BOOK_LEVELS));
  const bids = cumulative(book.bids.slice(0, BOOK_LEVELS));
  const deepest = Math.max(asks.at(-1)?.sum ?? 0, bids.at(-1)?.sum ?? 0, 1);
  const level = (side) => (l) =>
    h(
      "tr",
      { class: side },
      h("td", { class: "px" }, cents(l.price)),
      h("td", null, count(l.size, l.size < 100 ? 1 : 0)),
      h("td", null, h("i", { class: "bar", style: { width: `${(l.sum / deepest) * 100}%`, background: `var(--${venue})` } }), count(l.sum, l.sum < 100 ? 1 : 0)),
    );
  const width = asks.length && bids.length ? `买卖价差 ${cents(asks[0].price - bids[0].price)}` : "单边盘口";
  return h(
    "div",
    { class: "book" },
    h("h3", null, venueKey(venue), `${VENUES[venue]} · ${outcome}`),
    h(
      "table",
      null,
      h("thead", null, h("tr", null, h("th", { style: { textAlign: "left" } }, "价格"), h("th", null, "数量（份）"), h("th", null, "累计"))),
      h(
        "tbody",
        null,
        asks.length ? asks.reverse().map(level("ask")) : h("tr", null, h("td", { colspan: 3, class: "muted" }, "没有卖单")),
        h("tr", { class: "spread" }, h("td", { colspan: 3 }, width)),
        bids.length ? bids.map(level("bid")) : h("tr", null, h("td", { colspan: 3, class: "muted" }, "没有买单")),
      ),
    ),
  );
}

/** What the books on show are priced in, and how the other outcome's prices follow from them. */
function booksNote(names) {
  const [shown, other] = drawer.view === "second" ? [names[1], names[0]] : [names[0], names[1]];
  return drawer.view === "second"
    ? `按「${shown}」计价：由「${other}」的盘口换算，「${shown}」的卖价 = 100¢ − 「${other}」的买价。`
    : `按「${shown}」计价；「${other}」的卖价 = 100¢ − 这里的买价，买价 = 100¢ − 这里的卖价。`;
}

/** The sections every drawer has: a range picker, a history chart and its table twin. */
function historyParts() {
  const parts = {
    ranges: h("div", { class: "seg", role: "group", "aria-label": "时间范围" }),
    seriesLegend: h("div", { class: "legend", style: { margin: "10px 0 4px" } }),
    series: h("div"),
    seriesTable: h("details", { class: "data-table" }),
    facts: h("div", { class: "facts" }),
  };
  parts.seriesChart = new SeriesChart(parts.series);
  return parts;
}

// ── a pair ─────────────────────────────────────────────────────────────────

/** Builds the drawer's sections once per market; later refreshes fill them in place. */
function pairParts() {
  if (drawer.parts) return drawer.parts;
  const parts = {
    ...historyParts(),
    ...buyParts(),
    freshness: h("p", { class: "freshness", role: "status" }),
    viewPicker: h("div", { class: "seg compact", role: "group", "aria-label": "看哪个结果" }),
    quotes: h("div", { class: "quotes" }),
    dirs: h("div", { class: "seg", role: "group", "aria-label": "方向" }),
    verdict: h("div", { class: "verdict" }),
    plan: h("div", { class: "plan" }),
    curveLegend: h("div", { class: "legend", style: { margin: "12px 0 4px" } }),
    curve: h("div"),
    books: h("div", { class: "books" }),
    edge: h("div"),
    edgeTable: h("details", { class: "data-table" }),
  };
  parts.curveChart = new SeriesChart(parts.curve);
  parts.edgeChart = new SeriesChart(parts.edge);
  parts.edgeCard = card("这个机会的持续情况", "服务启动以来每分钟记录的可锁定利润；归零表示价差消失。", parts.edge, parts.edgeTable);
  const arbitrage = card("吃单套利拆解", "按两边实时盘口计算，价格均含吃单手续费。", parts.dirs, h("div", { style: { height: "10px" } }), parts.verdict, parts.plan, parts.curveLegend, parts.curve);
  // Opened from the outright-buy list, the sums for that come first.
  const [first, second] = drawer.buyFirst ? [parts.buyCard, arbitrage] : [arbitrage, parts.buyCard];
  const books = card("两边盘口", "", parts.books);
  parts.booksSub = books.querySelector(".sub");
  $("#drawer-body").replaceChildren(
    h("div", { class: "drawer-bar" }, parts.freshness, parts.viewPicker),
    parts.quotes,
    first,
    second,
    books,
    card("价格走势", "两边各自的历史价格，按上面选的结果计价。Predict 的历史接口只精确到 1%。", parts.ranges, parts.seriesLegend, parts.series, parts.seriesTable),
    parts.edgeCard,
    card("市场信息", null, parts.facts),
  );
  drawer.parts = parts;
  return parts;
}

function renderPair() {
  const { pair, info, directions, books, history } = drawer.detail;
  const parts = pairParts();
  const names = { predict: outcomesOf(pair, "predict"), poly: outcomesOf(pair, "poly") };
  renderHeader(pair, ["predict", "poly"]);
  // Quotes and books in the outcome on show, as the venues list that outcome's own book.
  const shown = viewIndex();
  renderViewPicker(parts.viewPicker, names.predict);
  fill(parts.quotes, ...["predict", "poly"].map((venue) => quoteTile(venue, quoteInView(pair[venue]), names[venue][shown])));

  // Direction picker: default to the one that pays more.
  if (!drawer.dir) {
    const [a, b] = directions;
    const better = (b.fill.profit ?? 0) > (a.fill.profit ?? 0) || ((a.fill.profit ?? 0) === (b.fill.profit ?? 0) && (b.net ?? -9) > (a.net ?? -9));
    drawer.dir = better ? b.dir : a.dir;
  }
  const venuesOf = (dir) => (dir === "predict_yes" ? ["predict", "poly"] : ["poly", "predict"]);
  fill(parts.dirs, 
    ...directions.map((d) => {
      const [yesVenue, noVenue] = venuesOf(d.dir);
      const pick = () => {
        drawer.dir = d.dir;
        renderPair();
      };
      return h(
        "button",
        { type: "button", "aria-pressed": String(d.dir === drawer.dir), onclick: pick },
        `${VENUES[yesVenue]} 买 ${names[yesVenue][0]} + ${VENUES[noVenue]} 买 ${names[noVenue][1]}`,
      );
    }),
  );

  const direction = directions.find((d) => d.dir === drawer.dir);
  const [yesVenue, noVenue] = venuesOf(direction.dir);
  const [yesName, noName] = [names[yesVenue][0], names[noVenue][1]];
  const taken = direction.fill;
  const locked = taken.profit > 0;
  // With a least size set, an opportunity smaller than it is one made of dust.
  const shares = drawer.detail.min_shares;
  const tooSmall = locked && shares > 0 && taken.shares < shares;
  parts.verdict.className = locked && !tooSmall ? "verdict good" : "verdict";
  fill(parts.verdict, 
    tooSmall
      ? `✕ 这个方向只能锁定 ${count(taken.shares, 1)} 份（${usd(taken.profit)}），不足设定的 ${count(shares)} 份`
      : locked
        ? `✓ 现在可锁定 ${usd(taken.profit)}：投入 ${usd(taken.cost)}，收益率 ${pct(taken.roi)}${taken.apy == null ? "" : `，年化 ${pct(taken.apy)}`}`
        : direction.net == null
          ? "✕ 这个方向有一条腿没有报价，无法成交"
          : `✕ 这个方向现在没有价差：第一档扣费后每份 ${signedCents(direction.net)}`,
  );
  // Quoted for a size, a leg's price is where that many shares can be had, not the top.
  const at = shares > 0 ? `（按 ${count(shares)} 份报价）` : "（第一档）";
  // A fee Predict did not give is an estimate, here as in the outright-buy sums.
  const guessed = (venue) => (venue === "predict" && !info.predict_fee_known ? "（费率按 2% 估算）" : "");
  const legRow = (venue, outcome, price, fee) =>
    planRow([venueKey(venue), `${VENUES[venue]} 买 ${outcome}${at}`], price == null ? "—" : `${cents(price)} + 手续费 ${cents(fee, 3)}${guessed(venue)}`);
  fill(parts.plan, 
    legRow(yesVenue, yesName, direction.yes_price, direction.yes_fee),
    legRow(noVenue, noName, direction.no_price, direction.no_fee),
    planRow("到期兑付（两份必有一份赢）", "100¢"),
    planRow("每份净价差", h("span", { class: direction.net > 0 ? "pos" : "" }, signedCents(direction.net)), "total"),
    ...(locked
      ? [
          planRow("沿盘口可成交", `${count(taken.shares, 1)} 份`),
          planRow("平均成交价", `${yesName} ${cents(taken.avg_yes)} · ${noName} ${cents(taken.avg_no)}`),
          planRow("需要本金（含手续费）", usd(taken.cost)),
          planRow("可锁定利润", h("span", { class: "pos" }, usd(taken.profit))),
          planRow("收益率 / 年化", `${pct(taken.roi)} / ${pct(taken.apy)}`),
        ]
      : []),
  );
  renderCurve(parts, direction, { yesVenue, noVenue, yesName, noName });
  renderBuy(parts);
  fill(parts.books, ...["predict", "poly"].map((venue) => bookLadder(venue, bookInView(books[venue]), names[venue][shown])));
  parts.booksSub.textContent = booksNote(names.predict);
  renderEdgeHistory(parts, history);

  const polyFee = info.poly_fee_rate > 0 ? `份数 × ${info.poly_fee_rate} × p × (1 − p)` : "免手续费";
  fill(parts.facts, 
    fact("分类", GROUPS[pair.group] ?? pair.group),
    fact("到期（Polymarket 标注）", pair.end ? `${dateTime(pair.end)}（${daysLeft(pair.days)}）` : "未标注"),
    ...(info.game_start ? [fact("开赛时间（Polymarket 标注）", `${dateTime(info.game_start)}${pair.in_play ? "，已开赛" : ""}`)] : []),
    fact("Predict 吃单费", `${info.predict_fee_bps / 100}% × min(p, 1 − p)${info.predict_fee_known ? "" : "（Predict 没给出，按此估算）"}`),
    fact("Polymarket 吃单费", info.poly_fee_type ? `${polyFee}（${info.poly_fee_type}）` : polyFee),
    // The venues' own names, untranslated: this is what to check before trading.
    fact("结果对应", `${info.predict_outcomes[0]} ↔ ${info.poly_outcomes[0]}，${info.predict_outcomes[1]} ↔ ${info.poly_outcomes[1]}`),
    fact("对齐依据", info.aligned_by_name ? "结果名称一致" : "名称写法不同，按顺序"),
    fact("Predict 24h 成交 / 流动性", `${usdWhole(pair.predict.volume24h)} / ${usdWhole(pair.predict.liquidity)}`),
    fact("Polymarket 24h 成交 / 流动性", `${usdWhole(pair.poly.volume24h)} / ${usdWhole(pair.poly.liquidity)}`),
    ...rewardFacts(pair, "Predict 积分"),
    fact("Predict 抵押生息", info.yield_bearing ? "是" : "否"),
    fact("挂买保本价 / 挂卖保本价", `${cents(pair.hedge.bid_max)} / ${cents(pair.hedge.ask_min)}`),
    fact("Predict 市场 ID", String(pair.id)),
  );
}

/**
 * The walk drawn as supply and demand: what the next share of the YES leg costs,
 * against what hedging it with the NO leg leaves (1 − the NO leg's cost). Where the
 * second runs above the first, each share locks in the difference.
 */
function renderCurve(parts, direction, { yesVenue, noVenue, yesName, noName }) {
  const steps = (leg, value) => {
    const levels = [];
    let from = 0;
    for (const [, unit, shares] of leg) {
      if (shares <= 0) continue;
      levels.push({ from, to: from + shares, y: value(unit) });
      from += shares;
    }
    return levels;
  };
  const buy = steps(direction.yes_leg, (unit) => unit);
  const hedge = steps(direction.no_leg, (unit) => 1 - unit);
  const total = (levels) => levels.at(-1)?.to ?? 0;
  const firstFew = (levels) => levels[Math.min(levels.length, 5) - 1]?.to ?? 0;
  const filled = direction.fill.shares;
  const span = Math.min(filled > 0 ? filled * 2 : Math.min(firstFew(buy), firstFew(hedge)), total(buy), total(hedge));
  const colors = { buy: `var(--${yesVenue})`, hedge: `var(--${noVenue})` };
  const names = { buy: `${VENUES[yesVenue]} 买 ${yesName} 的成本`, hedge: `用 ${VENUES[noVenue]} 买 ${noName} 对冲后剩余` };
  fill(parts.curveLegend, 
    h("span", null, h("i", { class: "key line", style: { background: colors.buy } }), names.buy),
    h("span", null, h("i", { class: "key line", style: { background: colors.hedge } }), names.hedge),
    h("span", null, h("i", { class: "key good", style: { borderRadius: "2px", opacity: 0.4 } }), "两线之间 = 可锁定利润"),
  );
  const polyline = (levels) => levels.filter((l) => l.from < span).flatMap((l) => [[l.from, l.y], [Math.min(l.to, span), l.y]]);
  const at = (levels, x) => levels.find((l) => x < l.to)?.y ?? levels.at(-1)?.y ?? null;

  // Shade the profit: every stretch, up to the filled size, where hedging pays more than buying costs.
  const edges = [...new Set([...buy, ...hedge].flatMap((l) => [l.from, l.to]).filter((x) => x <= filled))].sort((a, b) => a - b);
  if (edges.at(-1) !== filled) edges.push(filled);
  const rects = [];
  const profitTo = [[0, 0]];
  for (let i = 0; i + 1 < edges.length; i += 1) {
    const [x0, x1] = [edges[i], edges[i + 1]];
    const [cost, value] = [at(buy, x0), at(hedge, x0)];
    if (cost == null || value == null || value <= cost) continue;
    rects.push({ x0, x1, y0: cost, y1: value, fill: "var(--good)", opacity: 0.16 });
    profitTo.push([x1, profitTo.at(-1)[1] + (x1 - x0) * (value - cost)]);
  }
  const profitAt = (x) => {
    let sum = 0;
    for (let i = 1; i < profitTo.length; i += 1) {
      const [x1, upTo] = profitTo[i];
      const [x0, before] = profitTo[i - 1];
      if (x >= x1) sum = upTo;
      else if (x > x0) sum = before + ((x - x0) / (x1 - x0)) * (upTo - before);
    }
    return sum;
  };

  parts.curveChart.update({
    height: 200,
    label: "逐档成交曲线",
    emptyText: "有一边盘口是空的，画不出成交曲线",
    xDomain: [0, span || 1],
    series: span > 0 ? [{ name: names.buy, color: colors.buy, points: polyline(buy), endDot: false }, { name: names.hedge, color: colors.hedge, points: polyline(hedge), endDot: false }] : [],
    rects,
    markers: filled > 0 && filled <= span ? [{ x: filled, y: at(buy, Math.max(0, filled - 1e-9)), color: "var(--good)" }] : [],
    xTicks: niceTicks(0, span || 1, 4).filter((x) => x <= (span || 1)),
    xFormat: (x) => `${count(x)} 份`,
    yFormat: (y) => cents(y, 1),
    readout: (x) => {
      const [cost, value] = [at(buy, x), at(hedge, x)];
      if (cost == null || value == null) return null;
      return {
        x,
        title: `累计买到第 ${count(x)} 份时`,
        rows: [
          { name: "这一份的买入成本", color: colors.buy, value: cents(cost, 3), y: cost },
          { name: "对冲后剩余", color: colors.hedge, value: cents(value, 3), y: value },
          { name: "这一份的净价差", value: signedCents(value - cost) },
          { name: "到这里的累计利润", value: usd(profitAt(Math.min(x, filled))) },
        ],
      };
    },
  });
}

/** The in-memory record of this opportunity: `[time, net edge, profit, cost]` per minute. */
function renderEdgeHistory(parts, history) {
  parts.edgeCard.hidden = history.length < 2;
  if (history.length < 2) return;
  const points = history.map(([at, , profit]) => [at, profit]);
  parts.edgeChart.update({
    height: 150,
    label: "可锁定利润随时间变化",
    series: [{ name: "可锁定利润", color: "var(--good)", points, area: true }],
    // An area is read from its baseline, so the axis starts at zero.
    yDomain: [0, Math.max(...points.map((p) => p[1]), 1) * 1.2],
    xTicks: timeTicks(points[0][0], points.at(-1)[0]),
    xFormat: clock,
    yFormat: usdCompact,
    readout: timeReadout([{ name: "可锁定利润", color: "var(--good)", points }], { xFormat: dateTime, yFormat: usd }),
  });
  // The same record as a table, newest first, thinned to at most sixty rows.
  const stride = Math.max(1, Math.ceil(history.length / 60));
  const rows = history
    .filter((_, i) => (history.length - 1 - i) % stride === 0)
    .map(([at, net, profit, cost]) => h("tr", null, h("td", null, dateTime(at)), h("td", null, signedCents(net)), h("td", null, usd(profit)), h("td", null, usd(cost))))
    .reverse();
  const open = parts.edgeTable.open;
  fill(parts.edgeTable, 
    h("summary", null, "以表格查看"),
    h("div", { class: "scroll" }, h("table", null, h("thead", null, h("tr", null, h("th", null, "时间"), h("th", null, "每份净价差"), h("th", null, "可锁定利润"), h("th", null, "需要本金"))), h("tbody", null, rows))),
  );
  parts.edgeTable.open = open;
}

// ── buying one outcome outright ────────────────────────────────────────────

const planRow = (label, value, cls) => h("div", { class: cls ? `plan-row ${cls}` : "plan-row" }, h("span", null, label), h("b", null, value));

/**
 * Buys from a ladder of offers, best first, until `budget` USD is spent or the
 * next level costs more than `maxUnit` a share all in; with neither, takes
 * everything. Each level is `[price, all-in cost of a share kept, shares kept]`.
 * The same walk as the server's.
 */
function walkBuy(ladder, budget, maxUnit) {
  const bought = { shares: 0, cost: 0, worst: null, levels: 0 };
  for (const [price, unit, kept] of ladder) {
    if (!(unit > 0 && kept > 0) || (maxUnit != null && unit > maxUnit + 1e-9)) break;
    const left = budget == null ? Infinity : budget - bought.cost;
    if (left <= 1e-9) break;
    const take = Math.min(kept, left / unit);
    if (take <= 1e-9) continue;
    bought.shares += take;
    bought.cost += take * unit;
    bought.worst = price;
    bought.levels += 1;
  }
  bought.avg = bought.shares > 1e-9 ? bought.cost / bought.shares : null;
  return bought;
}

/** One outcome bought outright for the drawer's settings: `null` when Predict offers none of it. */
function buyQuote(outcome, { budget, anchor, minDiscount }, days) {
  const ladder = outcome.ladder;
  if (!ladder.length) return null;
  const [best, bestUnit] = ladder[0];
  // Without a budget, the best offer alone.
  const bought = walkBuy(budget > 0 ? ladder : ladder.slice(0, 1), budget > 0 ? budget : null, null);
  const avg = bought.avg ?? bestUnit;
  const reference = outcome.poly[anchor] ?? null;
  const discount = reference == null ? null : reference - avg;
  const roi = discount == null ? null : discount / avg;
  return {
    best,
    bestUnit,
    bought,
    avg,
    reference,
    discount,
    roi,
    apy: roi == null || days == null ? null : (roi * 365) / Math.max(days, 1),
    // Half a cent short is spent in full: sizes come rounded.
    filled: !(budget > 0) || bought.cost + 0.005 >= budget,
    room: reference == null ? null : walkBuy(ladder, null, reference - Math.max(minDiscount, 0)),
  };
}

/** The controls and sections of the outright-buy sums, built once per market. */
function buyParts() {
  const settings = drawer.buy;
  const budget = h("input", { type: "number", min: "0", step: "50", inputmode: "decimal", placeholder: "100", value: String(settings.budget), "aria-label": "预算（美元）" });
  const anchor = h(
    "select",
    { "aria-label": "参考价" },
    Object.entries(ANCHORS).map(([value, label]) => h("option", { value, selected: value === settings.anchor }, `Poly ${label}`)),
  );
  const threshold = h("input", {
    type: "number",
    step: "0.5",
    inputmode: "decimal",
    placeholder: "0",
    value: settings.minDiscount > 0 ? String(Math.round(settings.minDiscount * 1e4) / 100) : "",
    "aria-label": "最低折价（美分）",
  });
  const redraw = () => {
    if (drawer.parts && drawer.detail?.buy) renderBuy(drawer.parts);
  };
  budget.addEventListener("input", () => {
    const value = Number.parseFloat(budget.value);
    settings.budget = Number.isFinite(value) && value >= 0 ? value : 100;
    redraw();
  });
  anchor.addEventListener("change", () => {
    settings.anchor = anchor.value;
    redraw();
  });
  threshold.addEventListener("input", () => {
    const value = Number.parseFloat(threshold.value);
    settings.minDiscount = Number.isFinite(value) ? value / 100 : 0;
    redraw();
  });
  const parts = {
    buyOutcomes: h("div", { class: "seg", role: "group", "aria-label": "买哪个结果" }),
    buyVerdict: h("div", { class: "verdict" }),
    buyPlan: h("div", { class: "plan" }),
    buyNotes: h("div", { class: "buy-notes" }),
    buyLadder: h("div", { class: "buy-ladder" }),
  };
  parts.buyCard = card(
    "单边买入试算",
    "只在 Predict 买一个结果、不对冲：按 Predict 实时盘口逐档吃单，和 Polymarket 上同一个结果的价格比。改预算、参考价和门槛会立刻重算。",
    h(
      "div",
      { class: "calc" },
      parts.buyOutcomes,
      h("label", { class: "field" }, "预算 $", budget),
      h("label", { class: "field" }, "参考价", anchor),
      h("label", { class: "field", title: "每份至少比参考价便宜多少才算数；留空 = 只要更便宜" }, "折价 ≥", threshold, "¢"),
    ),
    parts.buyVerdict,
    parts.buyPlan,
    parts.buyNotes,
    parts.buyLadder,
  );
  return parts;
}

/**
 * What the sums come to, in a word: a buy that clears the reader's least discount,
 * one that is cheaper but not by that much, one that is not cheaper at all, or
 * none to be had. Books too old to trust come before all that.
 */
function buyVerdict(q, { name, polyName, anchorName, budget, threshold, stale }) {
  if (!q) return { tone: "", text: `✕ Predict 上现在没有人卖${name}` };
  if (q.reference == null) return { tone: "", text: `✕ Polymarket 上「${polyName}」现在没有${anchorName.replace("Polymarket ", "")}，没法比较` };
  if (stale) {
    const why = drawer.failure != null ? "盘口刷新失败" : "盘口已过期";
    return { tone: "stale", text: `⚠ ${why}，下面是 ${ago(bookAge())}读取的报价：上次算出每份折价 ${signedCents(q.discount)}，等待重新确认。`, again: true };
  }
  const bought = budget ? `${usd(q.bought.cost)} 买到 ${count(q.bought.shares, 1)} 份` : `第一档 ${count(q.bought.shares, 1)} 份`;
  const versus = `比 ${anchorName} ${cents(q.reference)}`;
  if (q.discount > 1e-9 && q.discount >= threshold - 1e-9) {
    return {
      tone: "good",
      text: `✓ 在 Predict 买${name}：${bought}，含费均价 ${cents(q.avg)}，${versus} 便宜 ${cents(q.discount)}（${pct(q.roi)}${q.apy == null ? "" : `，年化 ${pct(q.apy)}`}）`,
    };
  }
  if (q.discount > 1e-9) {
    return {
      tone: "short",
      text: `✕ 低于你的 ${cents(threshold)} 门槛：现在每份只便宜 ${cents(q.discount)}（含费均价 ${cents(q.avg)}，${versus}）。${
        q.room.shares > 1e-9 ? `每份都便宜 ${cents(threshold)} 以上的部分最多 ${usd(q.room.cost)}（${count(q.room.shares)} 份）` : "按这个门槛一份也买不到"
      }`,
    };
  }
  return { tone: "", text: `✕ 在 Predict 买${name}含费均价 ${cents(q.avg)}，${versus} ${q.discount < -1e-9 ? `贵 ${cents(-q.discount)}` : "一样"}` };
}

/** Fills in the outright-buy sums from the books on show and the drawer's settings. */
function renderBuy(parts) {
  const { pair, info, buy } = drawer.detail;
  const settings = drawer.buy;
  const names = outcomesOf(pair, "predict");
  const quotes = buy.outcomes.map((outcome) => buyQuote(outcome, settings, pair.days));
  const index = viewIndex();
  const stale = isStale();
  drawer.buyStale = stale;
  fill(parts.buyOutcomes, 
    ...buy.outcomes.map((outcome, i) => {
      const discount = quotes[i]?.discount;
      return h(
        "button",
        { type: "button", "aria-pressed": String(i === index), onclick: () => setView(outcome.outcome) },
        `买「${names[i]}」`,
        discount == null ? null : h("small", null, ` ${signedCents(discount)}`),
      );
    }),
  );

  const q = quotes[index];
  const outcome = buy.outcomes[index];
  const name = `「${names[index]}」`;
  const polyName = outcomesOf(pair, "poly")[index];
  const anchorName = `Polymarket ${ANCHORS[settings.anchor]}`;
  const budget = settings.budget > 0 ? settings.budget : null;
  const threshold = Math.max(settings.minDiscount, 0);
  const verdict = buyVerdict(q, { name, polyName, anchorName, budget, threshold, stale });
  parts.buyVerdict.className = verdict.tone ? `verdict ${verdict.tone}` : "verdict";
  fill(parts.buyVerdict, 
    verdict.text,
    verdict.again ? h("button", { type: "button", class: "btn small", onclick: readAgain }, "重新读取盘口") : null,
  );
  if (!q) {
    parts.buyPlan.replaceChildren();
    parts.buyLadder.replaceChildren();
  } else {
    const poly = outcome.poly;
    const sized = drawer.detail.min_shares > 0;
    const fee = `含手续费 ${info.predict_fee_bps / 100}% × min(p, 1 − p)${info.predict_fee_known ? "" : "（费率按 2% 估算）"}`;
    const rows = [
      planRow([venueKey("predict"), `Predict ${name}卖一`], `${cents(q.best)} · 到手 ${count(outcome.ladder[0][2], 1)} 份`),
      planRow(fee, `每份 ${cents(q.bestUnit, 3)}`),
    ];
    if (budget) {
      const reach = q.bought.levels > 1 ? `吃 ${q.bought.levels} 档，最高 ${cents(q.bought.worst)}` : "第一档就够";
      rows.push(planRow(`预算 ${usdCompact(budget)}`, q.filled ? reach : `盘口只够 ${usd(q.bought.cost)}（${reach}）`));
    }
    // For a size, Polymarket's prices are what that many shares average there.
    const polyPrices = sized
      ? `按 ${count(drawer.detail.min_shares)} 份均价：买 ${cents(poly.bid, 2)} / 卖 ${cents(poly.ask, 2)}`
      : `买一 ${cents(poly.bid)} / 卖一 ${cents(poly.ask)}${poly.width == null ? "" : `（价差 ${cents(poly.width)}）`}`;
    rows.push(
      planRow("到手份数 / 花费", `${count(q.bought.shares, 2)} 份 / ${usd(q.bought.cost)}`),
      planRow("含费均价", cents(q.avg, 3)),
      planRow([venueKey("poly"), `Polymarket「${polyName}」`], polyPrices),
      planRow(`参考价（${sized ? `${count(drawer.detail.min_shares)} 份均价，` : ""}${ANCHORS[settings.anchor]}）`, cents(q.reference, sized ? 2 : undefined)),
      planRow("每份折价", h("span", { class: verdict.tone === "good" ? "pos" : "" }, signedCents(q.discount)), "total"),
    );
    if (q.discount != null) {
      rows.push(
        planRow("按参考价折算", `${q.discount >= 0 ? "便宜" : "多花"} ${usd(Math.abs(q.discount * q.bought.shares))}，折价率 ${pct(q.roi)}`),
        planRow(`每份至少便宜 ${cents(threshold)} 时最多可买`, `${usd(q.room.cost)} · ${count(q.room.shares)} 份`),
      );
    }
    // Nothing is hedged: what the position comes to depends on the outcome.
    rows.push(planRow(`结算时：${name}成立 / 不成立`, `+${usd(q.bought.shares - q.bought.cost)} / −${usd(q.bought.cost)}`));
    fill(parts.buyPlan, ...rows);
    renderBuyLadder(parts, outcome.ladder, q, budget);
  }

  // Where to buy it, and what to check first.
  const label = predictLabelOf(pair);
  const unconfirmed = stale ? h("span", { class: "warn-text" }, "⚠ 报价未确认，先等盘口重新读取。") : null;
  const notes = [
    h(
      "p",
      null,
      h("a", { class: "venue-link", href: venueUrl(pair, "predict"), target: "_blank", rel: "noopener noreferrer" }, venueKey("predict"), "去 Predict 下单 ↗"),
      ` 打开的是事件页${label ? `，找到「${label}」这一行` : ""}，买「${names[index] === info.predict_outcomes[index] ? names[index] : `${names[index]}（${info.predict_outcomes[index]}）`}」。`,
      unconfirmed,
    ),
  ];
  if (pair.by_index) {
    notes.push(h("p", { class: "warn-text" }, `⚠ 两边结果名称写法不同，只能按顺序对应：Predict「${info.predict_outcomes[index]}」↔ Polymarket「${info.poly_outcomes[index]}」。下单前先确认是同一个结果，买反了就是反向押注。`));
  }
  if (pair.resolving) notes.push(h("p", { class: "warn-text" }, "⚠ 这个市场已有结果被提议、在结算流程中，价格多半已经在反映结果。"));
  if (pair.days != null && pair.days < 0) notes.push(h("p", { class: "warn-text" }, "⚠ 已过 Polymarket 标注的到期日，等待结算。"));
  fill(parts.buyNotes, ...notes);
}

/** The outcome's offers on Predict, level by level, with what the budget takes from each. */
function renderBuyLadder(parts, ladder, q, budget) {
  let spent = 0;
  let shares = 0;
  const rows = ladder.slice(0, BOOK_LEVELS).map(([price, unit, kept]) => {
    const take = budget == null ? 0 : Math.max(0, Math.min(kept, (budget - spent) / unit));
    spent += kept * unit;
    shares += kept;
    const margin = q.reference == null ? null : q.reference - unit;
    return h(
      "tr",
      { class: take > 1e-9 ? "in-budget" : null },
      h("td", null, cents(price)),
      h("td", null, cents(unit, 3)),
      h("td", null, count(kept, kept < 100 ? 1 : 0)),
      h("td", null, count(shares, shares < 100 ? 1 : 0)),
      h("td", null, usd(spent)),
      h("td", { class: margin != null && margin > 0 ? "pos" : null }, signedCents(margin)),
    );
  });
  // Levels past those listed, and whether the budget reaches into them.
  const unlisted = ladder.length - rows.length;
  const notes = [];
  if (budget) notes.push("底色标出的几档是这笔预算会吃到的。");
  if (unlisted > 0) {
    notes.push(
      q.bought.levels > BOOK_LEVELS
        ? `这笔预算吃到第 ${q.bought.levels} 档，表里只列出前 ${BOOK_LEVELS} 档，另有 ${unlisted} 档没有列出（上面的均价已经算上）。`
        : `另有 ${unlisted} 档更贵的卖单没有列出。`,
    );
  }
  fill(parts.buyLadder, 
    h(
      "div",
      { class: "scroll-x" },
      h(
        "table",
        { class: "ladder" },
        h(
          "thead",
          null,
          h("tr", null, ["卖价", "含费每份", "到手份数", "累计份数", "累计花费", "比参考价"].map((head) => h("th", { scope: "col" }, head))),
        ),
        h("tbody", null, rows),
      ),
    ),
    notes.length ? h("p", { class: "muted ladder-note" }, notes.join(" ")) : null,
  );
}

// ── a Predict-only market ──────────────────────────────────────────────────

function soloParts() {
  if (drawer.parts) return drawer.parts;
  const parts = {
    ...historyParts(),
    freshness: h("p", { class: "freshness", role: "status" }),
    viewPicker: h("div", { class: "seg compact", role: "group", "aria-label": "看哪个结果" }),
    quotes: h("div", { class: "quotes single" }),
    books: h("div", { class: "books single" }),
  };
  const books = card("盘口", "", parts.books);
  parts.booksSub = books.querySelector(".sub");
  $("#drawer-body").replaceChildren(
    h("div", { class: "drawer-bar" }, parts.freshness, parts.viewPicker),
    parts.quotes,
    books,
    card("价格走势", "按上面选的结果计价。Predict 的历史接口只精确到 1%。", parts.ranges, parts.seriesLegend, parts.series, parts.seriesTable),
    card("市场信息", "这个市场在 Polymarket 上没有对应，所以没有可比的价格。", parts.facts),
  );
  drawer.parts = parts;
  return parts;
}

function renderSolo() {
  const { market, info, book } = drawer.detail;
  const parts = soloParts();
  const names = outcomesOf(market);
  const [first, second] = names;
  renderHeader(market, ["predict"]);
  renderViewPicker(parts.viewPicker, names);
  fill(parts.quotes, quoteTile("predict", quoteInView(market.predict), names[viewIndex()]));
  fill(parts.books, bookLadder("predict", bookInView(book), names[viewIndex()]));
  parts.booksSub.textContent = booksNote(names);
  fill(parts.facts, 
    fact("分类", GROUPS[market.group] ?? market.group),
    fact("两个结果", `${first} / ${second}`),
    fact("买卖价差", cents(market.width)),
    fact("吃单费", `${info.fee_bps / 100}% × min(p, 1 − p)${info.fee_known === false ? "（Predict 没给出，按此估算）" : ""}`),
    fact("24h 成交 / 流动性", `${usdWhole(market.predict.volume24h)} / ${usdWhole(market.predict.liquidity)}`),
    ...rewardFacts(market, "积分"),
    fact("价格精度", `${info.precision} 位小数`),
    fact("Predict 市场 ID", String(market.id)),
  );
}

// ── price history ──────────────────────────────────────────────────────────

/** Rows for the table twin of a history chart: each time with every series' latest value. */
function historyRows(seriesList, cells) {
  const latest = (points) => {
    let i = -1;
    return (t) => {
      while (i + 1 < points.length && points[i + 1][0] <= t) i += 1;
      return i < 0 ? null : points[i][1];
    };
  };
  const lookups = seriesList.map(latest);
  const stamps = [...new Set(seriesList.flat().map((p) => p[0]))].sort((a, b) => a - b);
  const stride = Math.max(1, Math.ceil(stamps.length / 60));
  return stamps
    .filter((_, i) => (stamps.length - 1 - i) % stride === 0)
    .map((t) => h("tr", null, h("td", null, dateTime(t)), cells(lookups.map((at) => at(t))).map((text) => h("td", null, text))))
    .reverse();
}

async function loadSeries() {
  const { parts, id } = drawer;
  fill(parts.ranges, 
    ...Object.entries(RANGES).map(([range, label]) => {
      const pick = () => {
        drawer.range = range;
        loadSeries();
      };
      return h("button", { type: "button", "aria-pressed": String(range === drawer.range), onclick: pick }, label);
    }),
  );
  // The venues' history moves slowly: refetch on a new range, otherwise once a minute.
  const key = `${id}:${drawer.range}:${Math.floor(Date.now() / 60_000)}`;
  if (key === drawer.seriesKey) return;
  drawer.seriesKey = key;
  parts.series.classList.add("refetching");
  let body;
  try {
    body = await getJSON(`${endpoint()}/series?range=${drawer.range}`);
  } catch (error) {
    if (drawer.id !== id) return;
    drawer.seriesKey = null;
    parts.series.classList.remove("refetching");
    parts.seriesChart.update({ height: 200, series: [], emptyText: `读取历史价格失败：${error.message}` });
    return;
  }
  if (drawer.id !== id || body.range !== drawer.range) return;
  parts.series.classList.remove("refetching");
  drawer.seriesBody = body;
  renderSeries();
}

/** Draws the history last read, in the outcome on show. */
function renderSeries() {
  const { parts, kind, seriesBody: body } = drawer;
  if (!body || !parts?.seriesChart) return;
  const now = Math.floor(Date.now() / 1000);
  const paired = kind !== "solo";
  // The venues give the first outcome's prices; the second's are what is left of $1.
  const flip = drawer.view === "second";
  const inView = (points) => (flip ? points.map(([t, p]) => [t, complement(p)]) : points);
  const series = [{ name: "Predict", color: "var(--predict)", points: inView(body.predict), endLabel: paired ? "Predict" : null }];
  if (paired) series.push({ name: "Polymarket", color: "var(--poly)", points: inView(body.poly), endLabel: "Polymarket" });
  // Trades handed over by a wallet lookup, on the same axis.
  const marks = (drawer.marks ?? []).filter((m) => m.at >= body.from && m.at <= now);
  const outside = (drawer.marks?.length ?? 0) - marks.length;
  const markers = marks.map((m) => ({ x: m.at, y: flip ? complement(m.price) : m.price, color: `var(--${m.venue})`, className: "fill-mark", title: m.title }));
  const names = outcomesOf(paired ? drawer.detail.pair : drawer.detail.market, "predict");
  const legend = [h("span", { class: "muted" }, `按「${names[viewIndex()]}」计价`)];
  // One series needs no key: the card's title already names it.
  if (paired) legend.push(...series.map((s) => h("span", null, h("i", { class: "key line", style: { background: s.color } }), s.name)));
  // One venue may fail to answer; the other's history still shows.
  for (const [venue, reason] of Object.entries(body.errors ?? {})) {
    if (reason) legend.push(h("span", { class: "warn-text", title: reason }, `⚠ ${VENUES[venue]} 的历史价格这次没读到`));
  }
  if (drawer.marks?.length) {
    const wallets = new Set(drawer.marks.map((m) => m.address).filter(Boolean)).size;
    const whose = wallets > 1 ? `这 ${wallets} 个地址的成交` : "这个地址的成交";
    legend.push(h("span", null, h("i", { class: "key ring" }), `${whose} ${count(marks.length)} 笔${outside ? `（另有 ${count(outside)} 笔不在这个时间范围）` : ""}`));
  }
  fill(parts.seriesLegend, ...legend);
  parts.seriesChart.update({
    height: 210,
    label: paired ? "两边历史价格" : "Predict 历史价格",
    emptyText: "这个时间范围内没有历史价格",
    series,
    xTicks: timeTicks(body.from, now),
    xDomain: [body.from, now],
    xFormat: drawer.range === "1d" ? clock : monthDay,
    yFormat: (y) => cents(y, 1),
    markers,
    readout: timeReadout(series, {
      xFormat: dateTime,
      yFormat: (y) => cents(y),
      extra: ([predict, poly]) => (!paired || predict == null || poly == null ? [] : [{ name: "差距（Predict − Polymarket）", value: signedCents(predict - poly) }]),
    }),
  });

  // The same numbers as a table, for readers who cannot use the hover readout. The
  // venues sample at different moments, so each row shows both prices as of its time.
  const heads = paired ? ["时间", "Predict", "Polymarket", "差距"] : ["时间", "Predict"];
  const rows = historyRows(
    series.map((s) => s.points),
    ([predict, poly]) => (paired ? [cents(predict), cents(poly), signedCents(predict == null || poly == null ? null : predict - poly)] : [cents(predict)]),
  );
  fill(parts.seriesTable, 
    h("summary", null, "以表格查看"),
    h("div", { class: "scroll" }, h("table", null, h("thead", null, h("tr", null, heads.map((head) => h("th", null, head)))), h("tbody", null, rows))),
  );
}
