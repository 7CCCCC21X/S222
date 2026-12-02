// Spread Radar dashboard: polls the scanner's API and renders the board.

import { $, h, cents, signedCents, usd, usdWhole, usdCompact, pct, count, daysLeft, ago, dateTime, clock, monthDay, niceTicks, timeTicks, debounce } from "./util.js";
import { GapChart, SeriesChart, sparkline, timeReadout } from "./charts.js";

const GROUPS = {
  sports: "体育",
  esports: "电竞",
  politics: "政治",
  crypto: "加密",
  economics: "经济",
  finance: "金融",
  tech: "科技",
  culture: "文化",
  weather: "天气",
  other: "其他",
};
const VENUES = { predict: "Predict", poly: "Polymarket" };
const MODES_KEYS = ["taker", "maker", "gap"];
const PAGE = 100;
const MAX_ROWS = 500;

// ── state ──────────────────────────────────────────────────────────────────

const DEFAULTS = {
  mode: "taker",
  sort: "",
  order: "desc",
  q: "",
  groups: "",
  minProfit: "",
  minApy: "",
  minMaker: "0.5",
  maxWidth: "10",
  minVolume: "",
  minLiquidity: "",
  maxDays: "",
  crossed: false,
  twoSided: false,
  resolving: false,
  inPlay: true,
};

/** Text inputs, by filter name. */
const INPUTS = {
  q: "#f-q",
  minProfit: "#f-min-profit",
  minApy: "#f-min-apy",
  minMaker: "#f-min-maker",
  maxWidth: "#f-max-width",
  minVolume: "#f-min-volume",
  minLiquidity: "#f-min-liquidity",
  maxDays: "#f-max-days",
};
const CHECKS = { crossed: "#f-crossed", twoSided: "#f-two-sided", resolving: "#f-resolving", inPlay: "#f-in-play" };

const filters = readHash();
let limit = PAGE;
let status = null;
let data = null;
let board = [];
const titles = new Map();
let titlesVersion = null;
let pollTimer = null;

/** Filters live in the URL fragment, so a view can be bookmarked or shared. */
function readHash() {
  const params = new URLSearchParams(location.hash.slice(1));
  const result = { ...DEFAULTS };
  for (const [key, fallback] of Object.entries(DEFAULTS)) {
    if (!params.has(key)) continue;
    const raw = params.get(key);
    result[key] = typeof fallback === "boolean" ? raw === "1" : raw;
  }
  if (!MODES_KEYS.includes(result.mode)) result.mode = DEFAULTS.mode;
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

// ── table definitions ──────────────────────────────────────────────────────

const text = (value, cls) => h("span", { class: cls }, value);
const venueKey = (venue) => h("i", { class: `key ${venue}` });

function quotesCell(venue) {
  return [cents(venue.bid), h("span", { class: "muted" }, " / "), cents(venue.ask)];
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
  return [leg(yesVenue, row.outcomes[yesVenue][0], edge.yes_price), leg(noVenue, row.outcomes[noVenue][1], edge.no_price)];
}

function hedgeCell(row, side) {
  const bound = side === "buy" ? row.hedge.bid_max : row.hedge.ask_min;
  if (bound == null) return text("—", "muted");
  const best = side === "buy" ? row.predict.bid : row.predict.ask;
  const label = side === "buy" ? "现买一" : "现卖一";
  return [`${side === "buy" ? "≤" : "≥"} ${cents(bound)}`, h("span", { class: "cell-sub" }, `${label} ${cents(best)}`)];
}

function makerCell(row) {
  const { buy_edge: buy, sell_edge: sell } = row.hedge;
  if (row.maker == null) return text("—", "muted");
  const side = sell != null && (buy == null || sell > buy) ? "挂卖" : "挂买";
  return signedCell(row.maker, side);
}

const COLUMNS = {
  predictQuotes: { label: "Predict", sub: "买 / 卖", venue: "predict", cell: (r) => quotesCell(r.predict) },
  polyQuotes: { label: "Polymarket", sub: "买 / 卖", venue: "poly", cell: (r) => quotesCell(r.poly) },
  plan: { label: "做法", sub: "各买一份，到期合计兑付 $1", left: true, cell: planCell },
  net: { label: "净价差", sub: "每份，扣费后", sort: "net", cell: (r) => signedCell(r.edge?.net) },
  cost: {
    label: "可成交本金",
    sub: "按盘口深度",
    sort: "cost",
    cell: (r) => (r.depth ? [usd(r.depth.cost), h("span", { class: "cell-sub" }, `${count(r.depth.shares)} 份`)] : text("—", "muted")),
  },
  profit: { label: "可锁定利润", sort: "profit", cell: (r) => (r.depth ? text(usd(r.depth.profit), "pos") : text("—", "muted")) },
  roi: { label: "收益率", sort: "roi", cell: (r) => pct(r.depth?.roi) },
  apy: { label: "年化", sort: "apy", cell: (r) => pct(r.depth?.apy) },
  days: { label: "到期", sort: "days", ascending: true, cell: (r) => daysLeft(r.days) },
  bidMax: { label: "挂买保本价", sub: "Predict 买单不高于", cell: (r) => hedgeCell(r, "buy") },
  askMin: { label: "挂卖保本价", sub: "Predict 卖单不低于", cell: (r) => hedgeCell(r, "sell") },
  maker: { label: "挂单空间", sub: "按现最优价挂单", sort: "maker", cell: makerCell },
  predictVolume: { label: "Predict 24h", sub: "成交额", sort: "predict_volume", cell: (r) => usdWhole(r.predict.volume24h) },
  polyLiquidity: { label: "Polymarket", sub: "流动性", sort: "poly_liquidity", cell: (r) => usdWhole(r.poly.liquidity) },
  reward: { label: "积分 / 时", sub: "Predict 挂单奖励", sort: "reward", cell: (r) => (r.reward ? count(r.reward) : text("—", "muted")) },
  predictMid: { label: "Predict", sub: "中间价", venue: "predict", cell: (r) => cents(r.predict.mid) },
  polyMid: { label: "Polymarket", sub: "中间价", venue: "poly", cell: (r) => cents(r.poly.mid) },
  gap: { label: "中间价差", sub: "Predict − Polymarket", sort: "gap", cell: (r) => text(signedCents(r.gap), r.gap == null ? "muted" : "") },
};

const MODES = {
  taker: {
    sort: "profit",
    note: "两边同时吃单：在一边买 Yes、另一边买 No，成本合计低于 $1 的部分即锁定利润。默认按可锁定利润排序。",
    columns: ["predictQuotes", "polyQuotes", "plan", "net", "cost", "profit", "roi", "apy", "days"],
  },
  maker: {
    sort: "predict_volume",
    note: "在 Predict 挂单（免手续费），成交后立刻去 Polymarket 吃单对冲。保本价以内的挂单成交即有利润；默认按 Predict 成交额排序。",
    columns: ["predictQuotes", "polyQuotes", "bidMax", "askMin", "maker", "predictVolume", "polyLiquidity", "reward", "days"],
  },
  gap: {
    sort: "gap",
    note: "两边中间价的差距，只看两边买卖报价都够紧的市场。有差距不等于能套利，是否可成交看净价差。",
    columns: ["predictMid", "polyMid", "gap", "net", "predictVolume", "polyLiquidity", "days"],
  },
};
const sortKey = () => filters.sort || MODES[filters.mode].sort;

// ── API ────────────────────────────────────────────────────────────────────

async function getJSON(url) {
  const response = await fetch(url, { headers: { accept: "application/json" } });
  const body = await response.json().catch(() => null);
  if (!response.ok) throw new Error(body?.error ?? `HTTP ${response.status}`);
  return body;
}

function pairsQuery() {
  const params = new URLSearchParams({ sort: sortKey(), order: filters.order, limit: String(limit), points: "1" });
  const number = (key, name, scale = 1) => {
    const value = Number.parseFloat(filters[key]);
    if (Number.isFinite(value)) params.set(name, String(value * scale));
  };
  if (filters.q.trim()) params.set("q", filters.q.trim());
  if (filters.groups) params.set("groups", filters.groups);
  if (filters.mode === "taker") {
    number("minProfit", "min_profit");
    number("minApy", "min_apy", 0.01);
  } else {
    number("minVolume", "min_predict_volume");
    number("minLiquidity", "min_poly_liquidity");
  }
  if (filters.mode === "maker") number("minMaker", "min_maker", 0.01);
  if (filters.mode === "gap") number("maxWidth", "max_width", 0.01);
  number("maxDays", "max_days");
  if (filters.crossed) params.set("crossed", "1");
  if (filters.twoSided) params.set("two_sided", "1");
  if (filters.resolving) params.set("resolving", "1");
  if (!filters.inPlay) params.set("in_play", "0");
  return params;
}

/** One round: status first, then the board if there are prices to show. */
async function refresh() {
  clearTimeout(pollTimer);
  let delay = 5000;
  try {
    status = await getJSON("/api/status");
    renderStatus();
    if (status.prices) {
      data = await getJSON(`/api/pairs?${pairsQuery()}`);
      renderBoard();
      // Come back just after the next scan is due.
      const scan = status.scan_interval_secs * 1000;
      const next = status.prices.at + scan + status.prices.took_ms + 1200 - status.now;
      delay = Math.min(Math.max(next, 2500), scan);
    } else if (!data) {
      renderNoData();
    }
    loadTitles();
    loadBoardHistory();
    if (drawer.id != null) loadDetail();
  } catch (error) {
    renderOffline(error);
  }
  if (!document.hidden) pollTimer = setTimeout(refresh, delay);
}

async function loadTitles() {
  const version = status?.catalog?.built_at;
  if (!version || version === titlesVersion) return;
  titlesVersion = version;
  try {
    const body = await getJSON(`/api/titles?v=${version}`);
    for (const [id, title] of Object.entries(body.titles)) titles.set(Number(id), title);
  } catch {
    titlesVersion = null;
  }
}

let boardLoadedAt = 0;
async function loadBoardHistory() {
  if (Date.now() - boardLoadedAt < 60_000) return;
  boardLoadedAt = Date.now();
  try {
    board = (await getJSON("/api/board")).points;
    renderTiles();
  } catch {
    boardLoadedAt = 0;
  }
}

// ── status, notices, tiles ─────────────────────────────────────────────────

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
  renderTiles();
}

function tile(label, value, hint, trend) {
  return h("div", { class: "tile" }, h("div", { class: "label" }, label), h("div", { class: "value" }, value), h("div", { class: "hint", title: hint }, hint), trend);
}

function renderTiles() {
  const totals = status?.totals;
  const catalog = status?.catalog;
  const floor = status ? usd(status.min_counted_profit).replace(".00", "") : "$1";
  // A trend needs some history behind it: nothing is drawn for the first few minutes.
  const series = (index) => (board.length >= 5 ? sparkline(board.map((p) => p[index])) : null);
  const yieldOnCapital = totals && totals.capital > 0 ? totals.profit / totals.capital : null;
  $("#kpis").replaceChildren(
    tile("可锁定机会", totals ? count(totals.arbs) : "—", `扣费后利润 ≥ ${floor} 的市场`, series(1)),
    tile("可锁定利润合计", totals ? usdCompact(totals.profit) : "—", "把这些机会按盘口深度全部吃完", series(2)),
    tile("需占用本金", totals ? usdCompact(totals.capital) : "—", yieldOnCapital == null ? "锁到各市场结算" : `整体收益率 ${pct(yieldOnCapital)}，锁到结算`),
    tile("最高年化", totals?.best_apy != null ? pct(totals.best_apy) : "—", "上述机会中，按到期日折算"),
    tile(
      "已配对市场",
      totals ? count(totals.pairs) : catalog ? count(catalog.pairs) : "—",
      catalog ? `双边报价 ${count(totals?.two_sided)} · Predict 开放 ${count(catalog.predict_open)}` : "两边都在交易的同一问题",
    ),
  );
}

// ── board: chart + table ───────────────────────────────────────────────────

const gapChart = new GapChart($("#gap-chart"), {
  onPick: (id) => openDrawer(id),
  titleOf: (id) => titles.get(id) ?? `市场 #${id}`,
});

function renderBoard() {
  for (const el of [$("#gap-chart"), $("#pairs")]) el.classList.remove("refetching");
  const points = data.points;
  const arbs = points.filter((p) => p[3] != null && p[3] > 0).length;
  gapChart.setPoints(points, "当前筛选下没有两边报价都够紧的市场");
  $("#gap-legend").replaceChildren(
    h("span", null, h("i", { class: "key good" }), `扣费后可套利 ${count(arbs)}`),
    h("span", null, h("i", { class: "key" }), `其他 ${count(points.length - arbs)}`),
  );
  renderTable();
}

/** Before the first scan there is nothing to plot or list; say so instead of drawing empty frames. */
function renderNoData() {
  const waiting = status.state === "loading" ? "正在加载市场，马上就有数据…" : "还没有行情数据，原因见页面顶部的提示";
  gapChart.setPoints([], waiting);
  $("#gap-legend").replaceChildren();
  $("#table-sub").textContent = MODES[filters.mode].note;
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
  const tags = [h("span", { class: "tag" }, GROUPS[row.group] ?? row.group)];
  if (row.in_play) tags.push(h("span", { class: "tag warn", title: "比赛已经开始，价格跳动快，价差多为瞬时" }, "● 进行中"));
  if (row.resolving) tags.push(h("span", { class: "tag warn", title: "Predict 上已有结果被提议，正在结算流程中" }, "⚑ 结算中"));
  if (row.by_index) tags.push(h("span", { class: "tag", title: "两边的结果名称写法不同，按顺序对应。下单前请自行核对方向" }, "按顺序对齐"));
  return h("td", { class: "market" }, h("div", { class: "title", title: row.title }, row.title), h("div", { class: "tags" }, tags));
}

function renderTable() {
  const mode = MODES[filters.mode];
  $("#table-sub").textContent = mode.note;
  $("#pairs thead").replaceChildren(h("tr", null, h("th", { scope: "col" }, "市场"), mode.columns.map(headerCell)));
  const rows = data.rows.map((row) => {
    const open = () => openDrawer(row.id, row.title);
    return h(
      "tr",
      {
        tabindex: 0,
        "aria-selected": drawer.id === row.id ? "true" : null,
        onclick: open,
        onkeydown: (event) => {
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            open();
          }
        },
      },
      marketCell(row),
      mode.columns.map((key) => h("td", { class: COLUMNS[key].left ? "left" : null }, COLUMNS[key].cell(row))),
    );
  });
  const empty = h("tr", { class: "empty-row" }, h("td", { colspan: mode.columns.length + 1 }, "没有符合当前筛选的市场。放宽条件或点「重置」试试。"));
  $("#pairs tbody").replaceChildren(...(rows.length ? rows : [empty]));

  const shown = data.rows.length;
  $("#table-count").textContent = `共 ${count(data.total)} 个市场符合筛选，显示前 ${count(shown)} 个`;
  $("#more").hidden = shown >= data.total || limit >= MAX_ROWS;
}

// ── filters ────────────────────────────────────────────────────────────────

const refetch = debounce(() => refresh(), 250);

function onFiltersChanged() {
  limit = PAGE;
  writeHash();
  syncFilterControls();
  // Hold the current render, dimmed, until the new slice arrives.
  for (const el of [$("#gap-chart"), $("#pairs")]) el.classList.add("refetching");
  if (data) renderTable();
  refetch();
}

function syncFilterControls() {
  for (const button of $("#modes").children) button.setAttribute("aria-pressed", String(button.dataset.mode === filters.mode));
  for (const field of document.querySelectorAll("[data-modes]")) field.hidden = !field.dataset.modes.split(" ").includes(filters.mode);
  for (const [key, selector] of Object.entries(INPUTS)) {
    const input = $(selector);
    if (document.activeElement !== input) input.value = filters[key];
  }
  for (const [key, selector] of Object.entries(CHECKS)) $(selector).checked = filters[key];
  const chosen = filters.groups ? filters.groups.split(",") : [];
  $("#groups-btn").textContent = chosen.length ? `分类：${chosen.map((g) => GROUPS[g] ?? g).join("、")}` : "分类：全部";
  for (const box of $("#groups-pop").querySelectorAll("input")) box.checked = chosen.includes(box.value);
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

// ── detail drawer ──────────────────────────────────────────────────────────

const drawer = { id: null, dir: null, range: "1d", detail: null, opener: null, parts: null, seriesKey: null };

function openDrawer(id, title) {
  drawer.opener = document.activeElement;
  Object.assign(drawer, { id, dir: null, detail: null, parts: null, seriesKey: null });
  $("#drawer-title").textContent = title ?? titles.get(id) ?? `市场 #${id}`;
  $("#drawer-tags").replaceChildren();
  $("#drawer-links").replaceChildren();
  $("#drawer-body").replaceChildren(h("p", { class: "muted" }, "正在读取两边的实时盘口…"));
  $("#drawer").hidden = false;
  $("#scrim").hidden = false;
  $("#drawer-close").focus();
  if (data) renderTable();
  loadDetail();
}

function closeDrawer() {
  if (drawer.id == null) return;
  drawer.id = null;
  $("#drawer").hidden = true;
  $("#scrim").hidden = true;
  if (data) renderTable();
  drawer.opener?.focus?.();
}

async function loadDetail() {
  const id = drawer.id;
  try {
    const detail = await getJSON(`/api/pairs/${id}`);
    if (drawer.id !== id) return;
    drawer.detail = detail;
    renderDetail();
  } catch (error) {
    if (drawer.id !== id || drawer.detail) return;
    $("#drawer-body").replaceChildren(h("p", { class: "muted" }, `读取盘口失败：${error.message}`));
  }
}

/** Builds the drawer's sections once per market; later refreshes fill them in place. */
function drawerParts() {
  if (drawer.parts) return drawer.parts;
  const card = (title, sub, ...body) =>
    h("section", { class: "card" }, h("div", { class: "card-head" }, h("h2", null, title), sub ? h("p", { class: "sub" }, sub) : null), h("div", { class: "card-body" }, body));
  const parts = {
    quotes: h("div", { class: "quotes" }),
    dirs: h("div", { class: "seg", role: "group", "aria-label": "方向" }),
    verdict: h("div", { class: "verdict" }),
    plan: h("div", { class: "plan" }),
    curveLegend: h("div", { class: "legend", style: { margin: "12px 0 4px" } }),
    curve: h("div"),
    books: h("div", { class: "books" }),
    ranges: h("div", { class: "seg", role: "group", "aria-label": "时间范围" }),
    seriesLegend: h("div", { class: "legend", style: { margin: "10px 0 4px" } }),
    series: h("div"),
    seriesTable: h("details", { class: "data-table" }),
    edge: h("div"),
    facts: h("div", { class: "facts" }),
  };
  parts.curveChart = new SeriesChart(parts.curve);
  parts.seriesChart = new SeriesChart(parts.series);
  parts.edgeChart = new SeriesChart(parts.edge);
  parts.edgeTable = h("details", { class: "data-table" });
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

function renderDetail() {
  const { pair, info, directions, books, history } = drawer.detail;
  const parts = drawerParts();
  const [yesName, noName] = info.predict_outcomes;

  $("#drawer-title").textContent = pair.title;
  $("#drawer-tags").replaceChildren(...marketCell(pair).querySelector(".tags").children);
  $("#drawer-links").replaceChildren(
    ...["predict", "poly"].map((venue) =>
      h("a", { class: "venue-link", href: pair[venue].url, target: "_blank", rel: "noopener noreferrer" }, venueKey(venue), `在 ${VENUES[venue]} 打开 ↗`),
    ),
  );

  // Top of both books.
  parts.quotes.replaceChildren(
    ...["predict", "poly"].map((venue) => {
      const quote = pair[venue];
      return h(
        "div",
        { class: "quote" },
        h("div", { class: "name" }, venueKey(venue), `${VENUES[venue]} · ${info[`${venue}_outcomes`][0]}`),
        h("div", { class: "px num" }, cents(quote.bid), h("small", null, " 买 / "), cents(quote.ask), h("small", null, " 卖")),
        h("div", { class: "meta num" }, `买一 ${count(quote.bid_size)} 份 · 卖一 ${count(quote.ask_size)} 份`),
      );
    }),
  );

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
      return h(
        "button",
        {
          type: "button",
          "aria-pressed": String(d.dir === drawer.dir),
          onclick: () => {
            drawer.dir = d.dir;
            renderDetail();
          },
        },
        `${VENUES[yesVenue]} 买 ${info[`${yesVenue}_outcomes`][0]} + ${VENUES[noVenue]} 买 ${info[`${noVenue}_outcomes`][1]}`,
      );
    }),
  );

  const direction = directions.find((d) => d.dir === drawer.dir);
  const [yesVenue, noVenue] = venuesOf(direction.dir);
  const fill = direction.fill;
  const locked = fill.profit > 0;
  parts.verdict.className = locked ? "verdict good" : "verdict";
  parts.verdict.replaceChildren(
    locked
      ? `✓ 现在可锁定 ${usd(fill.profit)}：投入 ${usd(fill.cost)}，收益率 ${pct(fill.roi)}${fill.apy == null ? "" : `，年化 ${pct(fill.apy)}`}`
      : direction.net == null
        ? "✕ 这个方向有一条腿没有报价，无法成交"
        : `✕ 这个方向现在没有价差：第一档扣费后每份 ${signedCents(direction.net)}`,
  );
  const row = (label, value, cls) => h("div", { class: cls ? `plan-row ${cls}` : "plan-row" }, h("span", null, label), h("b", null, value));
  const legRow = (venue, outcome, price, fee) =>
    row([venueKey(venue), `${VENUES[venue]} 买 ${outcome}（第一档）`], price == null ? "—" : `${cents(price)} + 手续费 ${cents(fee, 3)}`);
  parts.plan.replaceChildren(
    legRow(yesVenue, info[`${yesVenue}_outcomes`][0], direction.yes_price, direction.yes_fee),
    legRow(noVenue, info[`${noVenue}_outcomes`][1], direction.no_price, direction.no_fee),
    row("到期兑付（两份必有一份赢）", "100¢"),
    row("每份净价差", h("span", { class: direction.net > 0 ? "pos" : "" }, signedCents(direction.net)), "total"),
    ...(locked
      ? [
          row("沿盘口可成交", `${count(fill.shares, 1)} 份`),
          row("平均成交价", `${info[`${yesVenue}_outcomes`][0]} ${cents(fill.avg_yes)} · ${info[`${noVenue}_outcomes`][1]} ${cents(fill.avg_no)}`),
          row("需要本金（含手续费）", usd(fill.cost)),
          row("可锁定利润", h("span", { class: "pos" }, usd(fill.profit))),
          row("收益率 / 年化", `${pct(fill.roi)} / ${pct(fill.apy)}`),
        ]
      : []),
  );
  renderCurve(parts, direction, { yesVenue, noVenue, yesName: info[`${yesVenue}_outcomes`][0], noName: info[`${noVenue}_outcomes`][1] });
  renderBooks(parts, books, info);

  // In-memory record of this opportunity.
  parts.edgeCard.hidden = history.length < 2;
  if (history.length >= 2) {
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

  const fact = (key, value) => h("div", null, h("span", { class: "k" }, key), h("span", { class: "v" }, value));
  const polyFee = info.poly_fee_rate > 0 ? `份数 × ${info.poly_fee_rate} × p × (1 − p)` : "免手续费";
  parts.facts.replaceChildren(
    fact("分类", GROUPS[pair.group] ?? pair.group),
    fact("到期（Polymarket 标注）", pair.end ? `${dateTime(pair.end)}（${daysLeft(pair.days)}）` : "未标注"),
    fact("Predict 吃单费", `${info.predict_fee_bps / 100}% × min(p, 1 − p)`),
    fact("Polymarket 吃单费", info.poly_fee_type ? `${polyFee}（${info.poly_fee_type}）` : polyFee),
    fact("结果对应", `${yesName} ↔ ${info.poly_outcomes[0]}，${noName} ↔ ${info.poly_outcomes[1]}`),
    fact("对齐依据", info.aligned_by_name ? "结果名称一致" : "名称写法不同，按顺序"),
    fact("Predict 24h 成交 / 流动性", `${usdWhole(pair.predict.volume24h)} / ${usdWhole(pair.predict.liquidity)}`),
    fact("Polymarket 24h 成交 / 流动性", `${usdWhole(pair.poly.volume24h)} / ${usdWhole(pair.poly.liquidity)}`),
    fact("Predict 挂单积分", pair.reward ? `${count(pair.reward)} / 小时` : "当前无奖励"),
    fact("Predict 抵押生息", info.yield_bearing ? "是" : "否"),
    fact("挂买保本价 / 挂卖保本价", `${cents(pair.hedge.bid_max)} / ${cents(pair.hedge.ask_min)}`),
    fact("Predict 市场 ID", String(pair.id)),
  );

  loadSeries();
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
      const [x1, total] = profitTo[i];
      const [x0, before] = profitTo[i - 1];
      if (x >= x1) sum = total;
      else if (x > x0) sum = before + ((x - x0) / (x1 - x0)) * (total - before);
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

function renderBooks(parts, books, info) {
  const LEVELS = 8;
  parts.books.replaceChildren(
    ...["predict", "poly"].map((venue) => {
      const asks = books[venue].asks.slice(0, LEVELS);
      const bids = books[venue].bids.slice(0, LEVELS);
      const cumulative = (levels) => {
        let sum = 0;
        return levels.map(([price, size]) => ({ price, size, sum: (sum += size) }));
      };
      const [askRows, bidRows] = [cumulative(asks), cumulative(bids)];
      const deepest = Math.max(askRows.at(-1)?.sum ?? 0, bidRows.at(-1)?.sum ?? 0, 1);
      const level = (side) => (l) =>
        h(
          "tr",
          { class: side },
          h("td", { class: "px" }, cents(l.price)),
          h("td", null, count(l.size, l.size < 100 ? 1 : 0)),
          h("td", null, h("i", { class: "bar", style: { width: `${(l.sum / deepest) * 100}%`, background: `var(--${venue})` } }), count(l.sum, l.sum < 100 ? 1 : 0)),
        );
      const width = asks.length && bids.length ? `买卖价差 ${cents(asks[0][0] - bids[0][0])}` : "单边盘口";
      return h(
        "div",
        { class: "book" },
        h("h3", null, venueKey(venue), `${VENUES[venue]} · ${info[`${venue}_outcomes`][0]}`),
        h(
          "table",
          null,
          h("thead", null, h("tr", null, h("th", { style: { textAlign: "left" } }, "价格"), h("th", null, "数量（份）"), h("th", null, "累计"))),
          h(
            "tbody",
            null,
            askRows.length ? askRows.reverse().map(level("ask")) : h("tr", null, h("td", { colspan: 3, class: "muted" }, "没有卖单")),
            h("tr", { class: "spread" }, h("td", { colspan: 3 }, width)),
            bidRows.length ? bidRows.map(level("bid")) : h("tr", null, h("td", { colspan: 3, class: "muted" }, "没有买单")),
          ),
        ),
      );
    }),
  );
}

const RANGES = { "1d": "1 天", "1w": "1 周", "1m": "1 月" };

async function loadSeries() {
  const parts = drawer.parts;
  const id = drawer.id;
  parts.ranges.replaceChildren(
    ...Object.entries(RANGES).map(([range, label]) =>
      h(
        "button",
        {
          type: "button",
          "aria-pressed": String(range === drawer.range),
          onclick: () => {
            drawer.range = range;
            loadSeries();
          },
        },
        label,
      ),
    ),
  );
  // The venues' history moves slowly: refetch on a new range, otherwise once a minute.
  const key = `${id}:${drawer.range}:${Math.floor(Date.now() / 60_000)}`;
  if (key === drawer.seriesKey) return;
  drawer.seriesKey = key;
  parts.series.classList.add("refetching");
  let body;
  try {
    body = await getJSON(`/api/pairs/${id}/series?range=${drawer.range}`);
  } catch (error) {
    if (drawer.id !== id) return;
    drawer.seriesKey = null;
    parts.series.classList.remove("refetching");
    parts.seriesChart.update({ height: 200, series: [], emptyText: `读取历史价格失败：${error.message}` });
    return;
  }
  if (drawer.id !== id || body.range !== drawer.range) return;
  parts.series.classList.remove("refetching");

  const series = [
    { name: "Predict", color: "var(--predict)", points: body.predict, endLabel: "Predict" },
    { name: "Polymarket", color: "var(--poly)", points: body.poly, endLabel: "Polymarket" },
  ];
  parts.seriesLegend.replaceChildren(...series.map((s) => h("span", null, h("i", { class: "key line", style: { background: s.color } }), s.name)));
  const xFormat = drawer.range === "1d" ? clock : monthDay;
  parts.seriesChart.update({
    height: 210,
    label: "两边历史价格",
    emptyText: "这个时间范围内两边都没有历史价格",
    series,
    xTicks: timeTicks(body.from, Math.floor(Date.now() / 1000)),
    xDomain: [body.from, Math.floor(Date.now() / 1000)],
    xFormat,
    yFormat: (y) => cents(y, 1),
    readout: timeReadout(series, {
      xFormat: dateTime,
      yFormat: (y) => cents(y),
      extra: ([predict, poly]) => (predict == null || poly == null ? [] : [{ name: "差距（Predict − Polymarket）", value: signedCents(predict - poly) }]),
    }),
  });

  // The same numbers as a table, for readers who cannot use the hover readout.
  // The venues sample at different moments, so each row shows both prices as of its time.
  const latest = (points) => {
    let i = -1;
    return (t) => {
      while (i + 1 < points.length && points[i + 1][0] <= t) i += 1;
      return i < 0 ? null : points[i][1];
    };
  };
  const [predictAt, polyAt] = [latest(body.predict), latest(body.poly)];
  const stamps = [...new Set([...body.predict, ...body.poly].map((p) => p[0]))].sort((a, b) => a - b);
  const stride = Math.max(1, Math.ceil(stamps.length / 60));
  const rows = stamps
    .filter((_, i) => (stamps.length - 1 - i) % stride === 0)
    .map((t) => {
      const [predict, poly] = [predictAt(t), polyAt(t)];
      const gap = predict == null || poly == null ? null : predict - poly;
      return h("tr", null, h("td", null, dateTime(t)), h("td", null, cents(predict)), h("td", null, cents(poly)), h("td", null, signedCents(gap)));
    })
    .reverse();
  parts.seriesTable.replaceChildren(
    h("summary", null, "以表格查看"),
    h(
      "div",
      { class: "scroll" },
      h("table", null, h("thead", null, h("tr", null, h("th", null, "时间"), h("th", null, "Predict"), h("th", null, "Polymarket"), h("th", null, "差距"))), h("tbody", null, rows)),
    ),
  );
}

// ── wiring ─────────────────────────────────────────────────────────────────

$("#drawer-close").addEventListener("click", closeDrawer);
$("#scrim").addEventListener("click", closeDrawer);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") closeDrawer();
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

setupFilters();
renderTiles();
refresh();
