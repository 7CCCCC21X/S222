// Looking back at a wallet: the markets it traded on either venue, and whether
// the scanner had an opportunity on record there at the time.

import { $, h, cents, signedCents, usd, count, dateTime, clock } from "./util.js";
import { VENUES, venueKey, titleOf, otherTitleOf, isTranslated, language, predictUrl } from "./labels.js";

/** Markets listed at a time; more come on request. */
const PAGE = 100;
/** Fills listed under a market before "and N more". */
const FILLS_SHOWN = 60;

const VERDICTS = {
  recorded: { glyph: "✓", label: "当时有记录", hint: "成交前后（对照窗口内）我们记录到了这个市场扣费后仍有价差" },
  missed: { glyph: "✗", label: "没记录到", hint: "那时扫描在运行，但没有记录到这个市场两边对冲扣费后有价差（只在 Predict 单边买入的折价不记录）" },
  no_data: { glyph: "—", label: "那时没在扫描", hint: "成交时服务没在运行，或者早于记录开始的时间" },
  untracked: { glyph: "·", label: "不在扫描范围", hint: "只在一个平台上有的市场，没有可比的另一边" },
};

const KINDS = { gone: "已不在目录（多半已结束）", solo: "只在 Predict", poly_only: "只在 Polymarket" };

let ctx = null;
/** The last lookup's answer, the request it answers, or why it failed. */
let result = null;
let resultKey = null;
let failure = null;
let loading = false;
let serial = 0;
/** What the list shows: one verdict or all, how many rows, which are open. */
let verdictShown = "all";
let shown = PAGE;
const open = new Set();
/** The opportunities on record lately, shown while no wallet is asked for. */
let recent = null;
let recentAt = 0;
/** Whether that list leaves out opportunities worth less than a dollar. */
let recentDust = false;

/** A wallet address cut short for reading: 0x7f74…043c. */
const short = (address) => `${address.slice(0, 6)}…${address.slice(-4)}`;
const requestKey = (f) => `${f.address.trim()}|${f.days}|${f.window}`;

/**
 * Wires the form. `options` gives `getJSON`, `openDrawer`, the page's `filters`
 * (the lookup keeps its wallet, days and window there, so a link can carry them)
 * and `persist`, which writes them to the address bar.
 */
export function setupTrace(options) {
  ctx = options;
  $("#trace-form").addEventListener("submit", (event) => {
    event.preventDefault();
    readForm();
    lookUp();
  });
  for (const id of ["#t-days", "#t-window"]) {
    $(id).addEventListener("change", () => {
      readForm();
      if (ctx.filters.address.trim()) lookUp();
    });
  }
}

function readForm() {
  const f = ctx.filters;
  f.address = $("#t-address").value.trim();
  f.days = $("#t-days").value;
  f.window = $("#t-window").value;
  ctx.persist();
}

/** Shows the view as the filters describe it: a lookup, or the latest records. */
export function showTrace() {
  const f = ctx.filters;
  if (document.activeElement !== $("#t-address")) $("#t-address").value = f.address;
  $("#t-days").value = f.days;
  $("#t-window").value = f.window;
  if (f.address.trim()) {
    if (requestKey(f) !== resultKey && !loading) lookUp();
    else render();
  } else {
    result = resultKey = failure = null;
    loadRecent();
  }
}

/** Draws again what is on screen, as after a change of title language. */
export function redrawTrace() {
  render();
}

/** Says where the records are kept and since when. Called with every status. */
export function traceStatus(status) {
  const records = status?.records;
  const note = $("#t-records");
  if (!records) {
    note.replaceChildren();
    return;
  }
  const since = records.since ? `从 ${dateTime(records.since / 1000)} 开始` : "还没开始";
  const kept = `${since}，共 ${count(records.episodes)} 个机会片段`;
  const code = (text) => h("code", null, text);
  if (records.persistent) {
    note.className = "trace-records";
    note.replaceChildren(`我们的记录保存在磁盘上，保留 ${count(records.retention_days)} 天；${kept}。早于开始时间的成交只能显示「那时没在扫描」。`);
  } else if (records.problem?.code === "permission_denied") {
    note.className = "trace-records warn";
    note.replaceChildren(
      "⚠ 记录只保存在内存里：数据目录不可写。在 Railway 上给服务加变量 ",
      code("RAILWAY_RUN_UID=0"),
      "（Volume 以 root 身份挂载）后重新部署。",
      `目前${kept}。`,
    );
  } else if (records.problem) {
    note.className = "trace-records warn";
    note.replaceChildren(`⚠ 记录只保存在内存里：数据目录无法使用（${records.problem.detail}）。目前${kept}。`);
  } else {
    note.className = "trace-records warn";
    note.replaceChildren("⚠ 记录只保存在内存里，重启或重新部署就会清空。在 Railway 给服务挂一个 Volume 就能长期保存（见 README）。", `目前${kept}。`);
  }
}

async function lookUp() {
  const mine = ++serial;
  const key = requestKey(ctx.filters);
  loading = true;
  failure = null;
  render();
  try {
    const query = new URLSearchParams({ address: ctx.filters.address, days: ctx.filters.days, window: ctx.filters.window });
    const body = await ctx.getJSON(`/api/trace?${query}`);
    if (mine !== serial) return;
    [result, resultKey] = [body, key];
    open.clear();
    [verdictShown, shown] = ["all", PAGE];
  } catch (error) {
    if (mine !== serial) return;
    [result, resultKey, failure] = [null, key, error.message];
  }
  loading = false;
  render();
}

async function loadRecent(force = false) {
  // The records move slowly: once a minute is plenty.
  if (recent && !force && Date.now() - recentAt < 60_000) {
    render();
    return;
  }
  try {
    recent = await ctx.getJSON(`/api/records?days=7&limit=200${recentDust ? "" : "&min_profit=1"}`);
    recentAt = Date.now();
  } catch (error) {
    recent = { error: error.message };
  }
  if (!ctx.filters.address.trim()) render();
}

// ── drawing ────────────────────────────────────────────────────────────────

function render() {
  const box = $("#t-result");
  if (loading) {
    box.replaceChildren(card(null, h("p", { class: "muted" }, "正在读取两边的成交……成交多的地址要十几秒。")));
  } else if (failure) {
    box.replaceChildren(card(null, h("p", { class: "muted" }, `查询失败：${failure}`)));
  } else if (result) {
    box.replaceChildren(...renderResult(result));
  } else {
    box.replaceChildren(renderRecent());
  }
}

const card = (title, ...body) =>
  h("section", { class: "card" }, title ? h("div", { class: "card-head" }, h("h2", null, title)) : null, h("div", { class: "card-body" }, body));

const tile = (label, value, hint) =>
  h("div", { class: "tile" }, h("div", { class: "label" }, label), h("div", { class: "value" }, value), h("div", { class: "hint", title: hint }, hint));

function badge(verdict) {
  const v = VERDICTS[verdict];
  return h("span", { class: `verdict-badge ${verdict}`, title: v.hint }, `${v.glyph} ${v.label}`);
}

function renderResult(body) {
  const s = body.summary;
  // What each venue gave for each wallet.
  const venues = body.venues.map((v) => {
    const who = [venueKey(v.venue), `${VENUES[v.venue]} · `, h("code", { title: v.address }, short(v.address)), "："];
    if (v.error) return h("li", { class: "warn" }, who, `读取失败（${v.error}）`);
    if (!v.fills) return h("li", { class: "muted" }, who, `最近 ${body.days} 天没有成交`);
    if (v.truncated) return h("li", null, who, `${count(v.fills)} 笔。成交太多，只取了最近这些，最早到 ${dateTime(v.oldest / 1000)}`);
    return h("li", null, who, `${count(v.fills)} 笔`);
  });
  const head = card(
    null,
    h("ul", { class: "trace-venues" }, venues),
    body.addresses.length === 1 ? h("p", { class: "muted small" }, "套利通常两边用不同的钱包：把对方在另一个平台的地址也填上，就能看到两条腿。") : null,
    h("p", { class: "muted small" }, "我们只记录两边对冲的吃单套利机会：只在 Predict 单边买入的成交，即使当时比 Polymarket 便宜，也会显示「没记录到」。"),
  );

  const tiles = h(
    "section",
    { class: "kpis", "aria-label": "回溯结果概览" },
    tile("交易过的市场", count(s.markets), `${count(s.fills)} 笔成交 · 最近 ${body.days} 天`),
    tile("当时有记录", count(s.recorded), `其中 ${count(s.fills_recorded)} 笔成交前后 ±${body.window_min} 分钟内有记录`),
    tile("没记录到", count(s.missed), "扫描在运行，没记录到价差"),
    tile("那时没在扫描", count(s.no_data), "早于记录开始，或服务没在运行"),
    tile("不在扫描范围", count(s.untracked), "只在一个平台上有的市场"),
  );
  if (!s.markets) return [head, tiles];

  // Which verdicts to list.
  const filter = h(
    "div",
    { class: "seg compact", role: "group", "aria-label": "按结论筛选" },
    ["all", "recorded", "missed", "no_data", "untracked"].map((key) => {
      const n = key === "all" ? s.markets : s[key];
      const label = key === "all" ? "全部" : VERDICTS[key].label;
      const pick = () => {
        [verdictShown, shown] = [key, PAGE];
        render();
      };
      return h("button", { type: "button", "aria-pressed": String(verdictShown === key), onclick: pick, disabled: !n || null }, `${label} ${count(n)}`);
    }),
  );
  const markets = body.markets.filter((m) => verdictShown === "all" || m.verdict === verdictShown);
  const rows = markets.slice(0, shown).flatMap((m) => marketRows(m, body));
  const table = h(
    "table",
    { class: "pairs trace-table" },
    h(
      "thead",
      null,
      h(
        "tr",
        null,
        h("th", { scope: "col" }, "市场"),
        h("th", { scope: "col" }, "成交", h("span", { class: "th-sub" }, "笔数 · 金额")),
        h("th", { scope: "col", class: "left" }, "买入（两边合计）", h("span", { class: "th-sub" }, "卖出不计入")),
        h("th", { scope: "col" }, "最近成交"),
        h("th", { scope: "col", class: "left" }, "我们的记录", h("span", { class: "th-sub" }, `成交前后 ±${body.window_min} 分钟`)),
      ),
    ),
    h("tbody", null, rows),
  );
  const more = markets.length > shown ? h("button", { type: "button", class: "btn", onclick: () => ((shown += PAGE), render()) }, "显示更多") : null;
  const list = h(
    "section",
    { class: "card" },
    h("div", { class: "card-head" }, h("h2", null, "交易过的市场"), h("p", { class: "sub" }, "按最近成交排序。点一行展开逐笔成交和我们的记录。"), filter),
    h("div", { class: "table-scroll", style: { marginTop: "8px" } }, table),
    h("div", { class: "table-foot" }, h("span", null, `共 ${count(markets.length)} 个市场，显示前 ${count(Math.min(shown, markets.length))} 个`), more),
  );
  return [head, tiles, list];
}

/** The names of a market's two outcomes, its first one first. */
function outcomeNames(m) {
  if (language() === "zh" && m.outcomes_zh) return m.outcomes_zh;
  return m.outcomes ?? ["是", "否"];
}

/** The best opportunity on record for a market: the one that would have locked in most. */
function bestRecord(records) {
  return records.reduce((best, r) => (!best || (r.best_profit ?? 0) > (best.best_profit ?? 0) || (r.best_profit == null && best.best_profit == null && r.peak_net > best.peak_net) ? r : best), null);
}

function marketRows(m, body) {
  const key = m.market_id ?? m.condition_id;
  const isOpen = open.has(key);
  const toggle = () => {
    if (open.has(key)) open.delete(key);
    else open.add(key);
    render();
  };
  const onKey = (event) => {
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    toggle();
  };
  const buys = m.fills.filter((f) => f.side === "buy").length;
  const names = outcomeNames(m);
  const bought = [m.buys.first && `${names[0]} ${count(m.buys.first.shares)} 份 @ ${cents(m.buys.first.avg)}`, m.buys.second && `${names[1]} ${count(m.buys.second.shares)} 份 @ ${cents(m.buys.second.avg)}`].filter(Boolean);
  const best = bestRecord(m.records);
  const title = h("div", { class: "title", lang: isTranslated(m) ? "zh" : "en", title: otherTitleOf(m) ?? m.title }, titleOf(m));
  const tags = h("div", { class: "tags" }, KINDS[m.kind] ? h("span", { class: "tag" }, KINDS[m.kind]) : null, m.records.length ? h("span", { class: "tag" }, `${count(m.records.length)} 段机会记录`) : null);
  const row = h(
    "tr",
    { tabindex: 0, "aria-expanded": String(isOpen), onclick: toggle, onkeydown: onKey },
    h("td", { class: "market" }, title, tags),
    h("td", null, `${count(m.fills.length)} 笔`, h("span", { class: "cell-sub" }, `买 ${count(buys)} · 卖 ${count(m.fills.length - buys)} · ${usd(m.volume)}`)),
    h(
      "td",
      { class: "left" },
      bought.length ? bought.map((line) => h("div", null, line)) : h("span", { class: "muted" }, "只有卖出"),
      m.buys.pair_cost != null ? h("span", { class: "cell-sub", title: "两种结果都买了：每对的平均成本，低于 100¢ 即锁定了价差（未计手续费）" }, `每对 ${cents(m.buys.pair_cost)} · ${count(m.buys.matched)} 对`) : null,
    ),
    h("td", null, dateTime(m.last_at / 1000), m.first_at !== m.last_at ? h("span", { class: "cell-sub" }, `起 ${dateTime(m.first_at / 1000)}`) : null),
    h(
      "td",
      { class: "left" },
      badge(m.verdict),
      best ? h("span", { class: "cell-sub" }, `最高净价差 ${signedCents(best.peak_net)}${best.best_profit != null ? ` · 可锁定 ${usd(best.best_profit)}` : ""}`) : null,
    ),
  );
  if (!isOpen) return [row];
  return [row, h("tr", { class: "trace-detail" }, h("td", { colspan: 5 }, detail(m, body)))];
}

/**
 * A market's fills as marks for its price history: each at its price in the
 * market's first outcome, a buy of the other outcome at p being 1 − p.
 */
function marksOf(m) {
  const names = outcomeNames(m);
  return m.fills
    .filter((f) => f.first != null)
    .map((f) => ({
      at: f.at / 1000,
      price: f.first ? f.price : 1 - f.price,
      venue: f.venue,
      address: f.address,
      title: `${dateTime(f.at / 1000)} ${VENUES[f.venue]} ${f.side === "buy" ? "买" : "卖"} ${names[f.first ? 0 : 1]} ${cents(f.price, 3)} × ${count(f.shares, 1)} 份`,
    }));
}

/** How long something lasted, in words: "不到 1 分钟", "12 分钟", "3 小时 5 分钟". */
function lasting(ms) {
  const minutes = Math.round(ms / 60_000);
  if (minutes < 1) return "不到 1 分钟";
  if (minutes < 60) return `${minutes} 分钟`;
  const hours = Math.floor(minutes / 60);
  return minutes % 60 ? `${hours} 小时 ${minutes % 60} 分钟` : `${hours} 小时`;
}

/** How far a fill was from the opportunity on record: during it, or minutes before or after. */
function offsetText(ms) {
  if (ms == null) return "";
  if (ms === 0) return "机会期间";
  const minutes = Math.abs(ms) / 60_000;
  const span = minutes < 1 ? `${Math.max(1, Math.round(Math.abs(ms) / 1000))} 秒` : `${Math.round(minutes)} 分钟`;
  return ms < 0 ? `机会出现前 ${span}` : `机会结束后 ${span}`;
}

/** Which way an opportunity went, in the market's own outcome names. */
function directionText(dir, names) {
  const [yes, no] = dir === "predict_yes" ? ["predict", "poly"] : ["poly", "predict"];
  return `${VENUES[yes]} 买 ${names[0]} + ${VENUES[no]} 买 ${names[1]}`;
}

function detail(m, body) {
  const names = outcomeNames(m);
  const manyWallets = body.addresses.length > 1;
  const fillRows = m.fills.slice(0, FILLS_SHOWN).map((f) => {
    const outcome = f.first == null ? f.outcome : names[f.first ? 0 : 1];
    const against = VERDICTS[f.verdict];
    const lean = f.dir_match == null ? "" : f.dir_match ? " · 方向一致" : " · 方向相反";
    return h(
      "tr",
      null,
      h("td", null, dateTime(f.at / 1000)),
      h("td", { class: "left" }, venueKey(f.venue), VENUES[f.venue]),
      manyWallets ? h("td", { class: "left" }, h("code", { title: f.address }, short(f.address))) : null,
      h("td", { class: "left" }, f.role === "maker" ? "挂单" : f.role === "taker" ? "吃单" : "—"),
      h("td", { class: "left" }, `${f.side === "buy" ? "买" : "卖"} ${outcome}`),
      h("td", null, cents(f.price, 3)),
      h("td", null, count(f.shares, 1)),
      h("td", null, usd(f.usd)),
      h("td", { title: against.hint }, `${against.glyph} ${against.label}${f.verdict === "recorded" ? `（${offsetText(f.offset_ms)}${lean}）` : ""}`),
    );
  });
  const fills = h(
    "div",
    { class: "data-table" },
    h("h3", null, "逐笔成交"),
    h(
      "div",
      { class: "scroll tall" },
      h(
        "table",
        null,
        h(
          "thead",
          null,
          h(
            "tr",
            null,
            h("th", null, "时间"),
            h("th", { class: "left" }, "平台"),
            manyWallets ? h("th", { class: "left" }, "地址") : null,
            h("th", { class: "left" }, "角色"),
            h("th", { class: "left" }, "成交"),
            h("th", null, "价格"),
            h("th", null, "份数"),
            h("th", null, "金额"),
            h("th", null, "对照"),
          ),
        ),
        h("tbody", null, fillRows),
      ),
    ),
    m.fills.length > FILLS_SHOWN ? h("p", { class: "muted small" }, `还有 ${count(m.fills.length - FILLS_SHOWN)} 笔更早的成交没有列出。`) : null,
  );

  const records = m.records.length
    ? h(
        "div",
        { class: "data-table" },
        h("h3", null, "我们记录到的机会"),
        h(
          "table",
          null,
          h(
            "thead",
            null,
            h(
              "tr",
              null,
              h("th", null, "时间段"),
              h("th", { class: "left" }, "方向"),
              h("th", null, "最高净价差"),
              h("th", null, "两腿价格"),
              h("th", null, "最多可锁定"),
              h("th", null, "份数"),
              h("th", null, "扫描次数"),
            ),
          ),
          h(
            "tbody",
            null,
            m.records.map((r) =>
              h(
                "tr",
                null,
                h("td", null, `${dateTime(r.first_seen / 1000)} – ${clock(r.last_seen / 1000)}`),
                h("td", { class: "left" }, directionText(r.dir, names)),
                h("td", null, signedCents(r.peak_net)),
                h("td", null, `${cents(r.yes_price)} + ${cents(r.no_price)}`),
                h("td", null, usd(r.best_profit)),
                h("td", null, count(r.best_shares)),
                h("td", null, count(r.scans)),
              ),
            ),
          ),
        ),
      )
    : h("p", { class: "muted small" }, m.tracked ? "这段时间我们没有记录到这个市场扣费后有价差。" : VERDICTS.untracked.hint);

  const actions = h(
    "div",
    { class: "trace-actions" },
    m.kind === "pair" && m.market_id != null
      ? h("button", { type: "button", class: "btn", onclick: () => ctx.openDrawer(m.market_id, "pair", titleOf(m), marksOf(m)) }, "打开市场详情（价格图上标出成交）")
      : null,
    m.predict_url ? h("a", { class: "venue-link", href: predictUrl(m.predict_url), target: "_blank", rel: "noopener noreferrer" }, venueKey("predict"), "在 Predict 打开 ↗") : null,
    m.poly_url ? h("a", { class: "venue-link", href: m.poly_url, target: "_blank", rel: "noopener noreferrer" }, venueKey("poly"), "在 Polymarket 打开 ↗") : null,
  );
  return [actions, fills, records];
}

/** The opportunities on record lately, while no wallet is asked for. */
function renderRecent() {
  if (!recent) return card("最近记录到的机会", h("p", { class: "muted" }, "正在读取……"));
  if (recent.error) return card("最近记录到的机会", h("p", { class: "muted" }, `读取失败：${recent.error}`));
  const rows = recent.rows.map((r) => {
    const market = { title: r.question, title_zh: r.title_zh };
    const openIt = r.on_board ? () => ctx.openDrawer(r.market_id, "pair", titleOf(market)) : null;
    const onKey = (event) => {
      if (!openIt || (event.key !== "Enter" && event.key !== " ")) return;
      event.preventDefault();
      openIt();
    };
    return h(
      "tr",
      { tabindex: openIt ? 0 : null, onclick: openIt, onkeydown: openIt ? onKey : null, class: openIt ? null : "static", title: openIt ? null : "这个市场已不在目录里" },
      h("td", { class: "market" }, h("div", { class: "title", lang: isTranslated(market) ? "zh" : "en" }, titleOf(market)), r.resolving ? h("div", { class: "tags" }, h("span", { class: "tag warn" }, "⚑ 结算中")) : null),
      h("td", null, `${dateTime(r.first_seen / 1000)} – ${clock(r.last_seen / 1000)}`, h("span", { class: "cell-sub" }, r.scans > 1 ? `持续 ${lasting(r.last_seen - r.first_seen)}` : "只出现了一轮")),
      // In the market's own outcome names, as Predict gives them.
      h("td", { class: "left" }, directionText(r.dir, outcomeNames(r))),
      h("td", null, signedCents(r.peak_net)),
      h("td", null, r.best_profit != null ? usd(r.best_profit) : "—", r.best_shares != null ? h("span", { class: "cell-sub" }, `${count(r.best_shares)} 份`) : null),
    );
  });
  const table = rows.length
    ? h(
        "div",
        { class: "table-scroll" },
        h(
          "table",
          { class: "pairs" },
          h(
            "thead",
            null,
            h(
              "tr",
              null,
              h("th", { scope: "col" }, "市场"),
              h("th", { scope: "col" }, "时间段"),
              h("th", { scope: "col", class: "left" }, "方向"),
              h("th", { scope: "col" }, "最高净价差", h("span", { class: "th-sub" }, "第一档，扣费后")),
              h("th", { scope: "col" }, "最多可锁定", h("span", { class: "th-sub" }, "按盘口深度")),
            ),
          ),
          h("tbody", null, rows),
        ),
      )
    : h("p", { class: "muted" }, recentDust ? "还没有记录。服务每轮扫描都会把扣费后仍有价差的市场记下来，刚启动时要等一会。" : "还没有可锁定 $1 以上的记录。可以切到「全部」看看小的。");
  const dust = h(
    "div",
    { class: "seg compact", role: "group", "aria-label": "按可锁定金额筛选" },
    [
      [false, "可锁定 ≥ $1"],
      [true, "全部"],
    ].map(([value, label]) =>
      h("button", { type: "button", "aria-pressed": String(recentDust === value), onclick: () => ((recentDust = value), loadRecent(true)) }, label),
    ),
  );
  return h(
    "section",
    { class: "card" },
    h("div", { class: "card-head" }, h("h2", null, "最近 7 天记录到的机会"), h("p", { class: "sub" }, "输入地址之前，这里列出我们自己的记录：哪些市场在什么时候两边对冲、扣费后有价差，最多能锁定多少。只在 Predict 单边买入的折价不在记录里。"), dust),
    h("div", { class: "card-body" }, table),
  );
}
