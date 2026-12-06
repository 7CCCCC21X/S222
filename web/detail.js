// The detail drawer: one market's live books, what they are worth, and its history.
// A pair shows both venues and the arbitrage between them; a Predict-only market
// shows its single book.

import { $, h, cents, signedCents, usd, usdWhole, usdCompact, pct, count, daysLeft, dateTime, dateTimeYear, clock, monthDay, niceTicks, timeTicks } from "./util.js";
import { SeriesChart, timeReadout } from "./charts.js";
import { GROUPS, VENUES, venueKey, venueUrl, titleOf, otherTitleOf, outcomesOf, tagsOf, rewardTerms, rewardState, rewardNext, passedOverNote } from "./labels.js";

const RANGES = { "1d": "1 天", "1w": "1 周", "1m": "1 月" };
/** Price levels shown on each side of a book. */
const BOOK_LEVELS = 8;

const drawer = { id: null, kind: null, dir: null, range: "1d", detail: null, opener: null, parts: null, seriesKey: null };
let getJSON = null;
let onToggle = () => {};
/** Finds the table row of a market, for returning focus to it. */
let rowOf = () => null;
/** The query the list's settings add to a detail request, such as the size to quote for. */
let detailQuery = () => "";

const endpoint = () => (drawer.kind === "solo" ? `/api/solo/${drawer.id}` : `/api/pairs/${drawer.id}`);

/** The id of the market the drawer shows, or `null` when it is closed. */
export const openMarket = () => drawer.id;

export function setupDrawer(options) {
  getJSON = options.getJSON;
  onToggle = options.onToggle;
  rowOf = options.rowOf;
  detailQuery = options.query;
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
 * `at` in unix seconds and `price` in the market's first outcome.
 */
export function openDrawer(id, kind, title, marks = null) {
  drawer.opener = document.activeElement;
  Object.assign(drawer, { id, kind, dir: null, detail: null, parts: null, seriesKey: null, marks });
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
  $("#drawer").hidden = true;
  $("#scrim").hidden = true;
  setBackdropInert(false);
  onToggle();
  // Focus goes back to where the reader was: the control that opened the drawer,
  // or the market's row when the table has been redrawn since.
  const opener = drawer.opener?.isConnected ? drawer.opener : rowOf(id);
  opener?.focus?.();
}

/** Reads the open market's books again. Called on every refresh of the board. */
export function refreshDrawer() {
  if (drawer.id != null) loadDetail();
}

async function loadDetail() {
  const id = drawer.id;
  try {
    const detail = await getJSON(endpoint() + detailQuery());
    if (drawer.id !== id) return;
    drawer.detail = detail;
    render();
  } catch (error) {
    if (drawer.id !== id || drawer.detail) return;
    $("#drawer-body").replaceChildren(h("p", { class: "muted" }, `读取盘口失败：${error.message}`));
  }
}

function render() {
  if (drawer.kind === "solo") renderSolo();
  else renderPair();
  loadSeries();
}

const card = (title, sub, ...body) =>
  h("section", { class: "card" }, h("div", { class: "card-head" }, h("h2", null, title), sub ? h("p", { class: "sub" }, sub) : null), h("div", { class: "card-body" }, body));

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
  $("#drawer-body").replaceChildren(
    parts.quotes,
    card("吃单套利拆解", "按两边实时盘口计算，价格均含吃单手续费。", parts.dirs, h("div", { style: { height: "10px" } }), parts.verdict, parts.plan, parts.curveLegend, parts.curve),
    card("两边盘口", "都按第一个结果计价；买另一个结果的价格 = 1 − 这里的买价。", parts.books),
    card("价格走势", "两边各自的历史价格。Predict 的历史接口只精确到 1%。", parts.ranges, parts.seriesLegend, parts.series, parts.seriesTable),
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
  parts.quotes.replaceChildren(...["predict", "poly"].map((venue) => quoteTile(venue, pair[venue], names[venue][0])));

  // Direction picker: default to the one that pays more.
  if (!drawer.dir) {
    const [a, b] = directions;
    const better = (b.fill.profit ?? 0) > (a.fill.profit ?? 0) || ((a.fill.profit ?? 0) === (b.fill.profit ?? 0) && (b.net ?? -9) > (a.net ?? -9));
    drawer.dir = better ? b.dir : a.dir;
  }
  const venuesOf = (dir) => (dir === "predict_yes" ? ["predict", "poly"] : ["poly", "predict"]);
  parts.dirs.replaceChildren(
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
  const fill = direction.fill;
  const locked = fill.profit > 0;
  // With a least size set, an opportunity smaller than it is one made of dust.
  const shares = drawer.detail.min_shares;
  const tooSmall = locked && shares > 0 && fill.shares < shares;
  parts.verdict.className = locked && !tooSmall ? "verdict good" : "verdict";
  parts.verdict.replaceChildren(
    tooSmall
      ? `✕ 这个方向只能锁定 ${count(fill.shares, 1)} 份（${usd(fill.profit)}），不足设定的 ${count(shares)} 份`
      : locked
        ? `✓ 现在可锁定 ${usd(fill.profit)}：投入 ${usd(fill.cost)}，收益率 ${pct(fill.roi)}${fill.apy == null ? "" : `，年化 ${pct(fill.apy)}`}`
        : direction.net == null
          ? "✕ 这个方向有一条腿没有报价，无法成交"
          : `✕ 这个方向现在没有价差：第一档扣费后每份 ${signedCents(direction.net)}`,
  );
  const row = (label, value, cls) => h("div", { class: cls ? `plan-row ${cls}` : "plan-row" }, h("span", null, label), h("b", null, value));
  const legRow = (venue, outcome, price, fee) =>
    row([venueKey(venue), `${VENUES[venue]} 买 ${outcome}（第一档）`], price == null ? "—" : `${cents(price)} + 手续费 ${cents(fee, 3)}`);
  parts.plan.replaceChildren(
    legRow(yesVenue, yesName, direction.yes_price, direction.yes_fee),
    legRow(noVenue, noName, direction.no_price, direction.no_fee),
    row("到期兑付（两份必有一份赢）", "100¢"),
    row("每份净价差", h("span", { class: direction.net > 0 ? "pos" : "" }, signedCents(direction.net)), "total"),
    ...(locked
      ? [
          row("沿盘口可成交", `${count(fill.shares, 1)} 份`),
          row("平均成交价", `${yesName} ${cents(fill.avg_yes)} · ${noName} ${cents(fill.avg_no)}`),
          row("需要本金（含手续费）", usd(fill.cost)),
          row("可锁定利润", h("span", { class: "pos" }, usd(fill.profit))),
          row("收益率 / 年化", `${pct(fill.roi)} / ${pct(fill.apy)}`),
        ]
      : []),
  );
  renderCurve(parts, direction, { yesVenue, noVenue, yesName, noName });
  parts.books.replaceChildren(...["predict", "poly"].map((venue) => bookLadder(venue, books[venue], names[venue][0])));
  renderEdgeHistory(parts, history);

  const polyFee = info.poly_fee_rate > 0 ? `份数 × ${info.poly_fee_rate} × p × (1 − p)` : "免手续费";
  parts.facts.replaceChildren(
    fact("分类", GROUPS[pair.group] ?? pair.group),
    fact("到期（Polymarket 标注）", pair.end ? `${dateTime(pair.end)}（${daysLeft(pair.days)}）` : "未标注"),
    ...(info.game_start ? [fact("开赛时间（Polymarket 标注）", `${dateTime(info.game_start)}${pair.in_play ? "，已开赛" : ""}`)] : []),
    fact("Predict 吃单费", `${info.predict_fee_bps / 100}% × min(p, 1 − p)`),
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
  parts.curveLegend.replaceChildren(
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
  parts.edgeTable.replaceChildren(
    h("summary", null, "以表格查看"),
    h("div", { class: "scroll" }, h("table", null, h("thead", null, h("tr", null, h("th", null, "时间"), h("th", null, "每份净价差"), h("th", null, "可锁定利润"), h("th", null, "需要本金"))), h("tbody", null, rows))),
  );
  parts.edgeTable.open = open;
}

// ── a Predict-only market ──────────────────────────────────────────────────

function soloParts() {
  if (drawer.parts) return drawer.parts;
  const parts = { ...historyParts(), quotes: h("div", { class: "quotes single" }), books: h("div", { class: "books single" }) };
  $("#drawer-body").replaceChildren(
    parts.quotes,
    card("盘口", "按第一个结果计价；买另一个结果的价格 = 1 − 这里的买价。", parts.books),
    card("价格走势", "Predict 的历史接口只精确到 1%。", parts.ranges, parts.series, parts.seriesTable),
    card("市场信息", "这个市场在 Polymarket 上没有对应，所以没有可比的价格。", parts.facts),
  );
  drawer.parts = parts;
  return parts;
}

function renderSolo() {
  const { market, info, book } = drawer.detail;
  const parts = soloParts();
  const [first, second] = outcomesOf(market);
  renderHeader(market, ["predict"]);
  parts.quotes.replaceChildren(quoteTile("predict", market.predict, first));
  parts.books.replaceChildren(bookLadder("predict", book, first));
  parts.facts.replaceChildren(
    fact("分类", GROUPS[market.group] ?? market.group),
    fact("两个结果", `${first} / ${second}`),
    fact("买卖价差", cents(market.width)),
    fact("吃单费", `${info.fee_bps / 100}% × min(p, 1 − p)`),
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
  const { parts, id, kind } = drawer;
  parts.ranges.replaceChildren(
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

  const now = Math.floor(Date.now() / 1000);
  const paired = kind !== "solo";
  const series = [{ name: "Predict", color: "var(--predict)", points: body.predict, endLabel: paired ? "Predict" : null }];
  if (paired) series.push({ name: "Polymarket", color: "var(--poly)", points: body.poly, endLabel: "Polymarket" });
  // Trades handed over by a wallet lookup, on the axis of the first outcome.
  const marks = (drawer.marks ?? []).filter((m) => m.at >= body.from && m.at <= now);
  const outside = (drawer.marks?.length ?? 0) - marks.length;
  const markers = marks.map((m) => ({ x: m.at, y: m.price, color: `var(--${m.venue})`, className: "fill-mark", title: m.title }));
  // One series needs no legend: the card's title already names it.
  const legend = paired ? series.map((s) => h("span", null, h("i", { class: "key line", style: { background: s.color } }), s.name)) : [];
  if (drawer.marks?.length) {
    legend.push(h("span", null, h("i", { class: "key ring" }), `这个地址的成交 ${count(marks.length)} 笔${outside ? `（另有 ${count(outside)} 笔不在这个时间范围）` : ""}`));
  }
  parts.seriesLegend.replaceChildren(...legend);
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
  parts.seriesTable.replaceChildren(
    h("summary", null, "以表格查看"),
    h("div", { class: "scroll" }, h("table", null, h("thead", null, h("tr", null, heads.map((head) => h("th", null, head)))), h("tbody", null, rows))),
  );
}
