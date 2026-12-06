// Names, the reader's title language, and the tags shown beside a market.

import { h, cents, count, dateTime, dateTimeYear } from "./util.js";

export const GROUPS = {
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

export const VENUES = { predict: "Predict", poly: "Polymarket" };

/** A coloured dot that keys text to a venue. */
export const venueKey = (venue) => h("i", { class: `key ${venue}` });

// ── title language ─────────────────────────────────────────────────────────

const STORAGE_KEY = "titleLang";

function savedLanguage() {
  try {
    return localStorage.getItem(STORAGE_KEY) === "en" ? "en" : "zh";
  } catch {
    return "zh";
  }
}

let current = savedLanguage();

/** `"zh"` for Predict's Chinese translations where they exist, `"en"` for the original wording. */
export const language = () => current;

export function setLanguage(next) {
  current = next === "en" ? "en" : "zh";
  try {
    localStorage.setItem(STORAGE_KEY, current);
  } catch {
    // Private browsing: the choice lasts for this visit.
  }
}

/** Whether a row's title is shown in translation. */
export const isTranslated = (row) => current === "zh" && Boolean(row.title_zh);

/** The title to show: translated when the reader wants Chinese and a translation exists. */
export const titleOf = (row) => (isTranslated(row) ? row.title_zh : row.title);

/** The wording not shown, for a tooltip or a second line; `null` when there is only one. */
export const otherTitleOf = (row) => (isTranslated(row) ? row.title : null);

/**
 * Names of a market's two outcomes, the one its book is priced in first. Pairs
 * carry one pair of names per venue; the translation is shared, since both
 * venues ask the same question.
 */
export function outcomesOf(row, venue = "predict") {
  if (current === "zh" && row.outcomes_zh) return row.outcomes_zh;
  return Array.isArray(row.outcomes) ? row.outcomes : row.outcomes[venue];
}

/**
 * A venue's own page for a market. Predict's site has a Chinese edition under
 * `/zh-cn`, which is where a reader of Chinese titles is sent.
 */
export function venueUrl(market, venue) {
  const url = market[venue].url;
  return venue === "predict" ? predictUrl(url) : url;
}

/** A Predict page in the reader's language: its Chinese edition while titles are shown in Chinese. */
export function predictUrl(url) {
  if (!url || current !== "zh") return url;
  return url.replace("//predict.fun/market/", "//predict.fun/zh-cn/market/");
}

// ── quotes by size ─────────────────────────────────────────────────────────

/**
 * The top of a book that a quote for `shares` passed over, spelled out for a
 * tooltip. Polymarket's top comes without sizes.
 */
export function passedOverNote(top, shares) {
  const side = (label, price, size) => (price == null ? null : `${label} ${cents(price)}${size == null ? "" : ` × ${count(size, size < 100 ? 1 : 0)} 份`}`);
  const sides = [side("买", top.bid, top.bid_size), side("卖", top.ask, top.ask_size)].filter(Boolean);
  return `盘口第一档：${sides.join("，")}。\n凑不够 ${count(shares)} 份，报价取往下累计到 ${count(shares)} 份的那一档。`;
}

// ── Predict Points ─────────────────────────────────────────────────────────

/** What a resting order needs to earn points on a market, in a few words: "价差 ≤ 6¢ · ≥ 100 份". */
export function rewardTerms(reward) {
  const terms = [];
  if (reward.max_spread != null) terms.push(`价差 ≤ ${cents(reward.max_spread)}`);
  if (reward.min_shares != null) terms.push(`≥ ${count(reward.min_shares)} 份`);
  return terms.join(" · ");
}

/** Whether the market is earning right now, as Predict's spread rule has it. */
export function rewardState(reward) {
  if (reward.counting === false) return "现在买卖价差过宽，暂不计分";
  if (reward.counting == null) return "现在只有单边报价";
  return "现在计分中";
}

/** The reward period after the running one, in a few words: "12-02 15:15 起 500 PP/时". */
export const rewardNext = (next) => `${dateTime(next.starts)} 起 ${count(next.rate)} PP/时`;

/** A market's reward periods spelled out, for a tooltip: the running one, then the next. */
export function rewardNote(reward, next) {
  const lines = [];
  if (reward) {
    lines.push(`Predict 积分已激活：每小时 ${count(reward.rate)} PP，由符合条件的挂单分享`);
    if (reward.ends != null) lines.push(`本期到 ${dateTimeYear(reward.ends)}`);
    const terms = [];
    if (reward.max_spread != null) terms.push(`买一卖一相差不超过 ${cents(reward.max_spread)}`);
    if (reward.min_shares != null) terms.push(`单笔挂单至少 ${count(reward.min_shares)} 份`);
    if (terms.length) lines.push(`计分条件：${terms.join("，")}`);
    lines.push(rewardState(reward));
  } else {
    lines.push("Predict 积分现在没有激活");
  }
  if (next) lines.push(`下一期：${rewardNext(next)}`);
  return lines.join("\n");
}

// ── tags ───────────────────────────────────────────────────────────────────

const tag = (label, title, warn) => h("span", { class: warn ? "tag warn" : "tag", title }, label);

/**
 * The small labels under a market's title: its topic and anything to be careful
 * about. `points` adds the Predict Points on offer, where no column shows them.
 */
export function tagsOf(row, { points = true } = {}) {
  const tags = [tag(GROUPS[row.group] ?? row.group)];
  if (points && row.reward) tags.push(tag(`积分 ${count(row.reward.rate)} PP/时`, rewardNote(row.reward, row.reward_next)));
  if (row.round) tags.push(tag("涨跌轮次", "滚动开盘的涨跌盘，每期只存活几分钟到一天"));
  if (row.in_play) tags.push(tag("● 进行中", "比赛已经开始，价格跳动快，价差多为瞬时", true));
  else if (row.match) tags.push(tag("单场比赛", "一场比赛的市场，赛后很快结算"));
  if (row.resolving) tags.push(tag("⚑ 结算中", resolvingNote(row), true));
  if (row.by_index) tags.push(tag("按顺序对齐", "两边的结果名称写法不同，按顺序对应。下单前请自行核对方向", true));
  if (row.fee_known === false) tags.push(tag("费率未知", "Predict 没有给出这个市场的吃单费率，按 2% 估算", true));
  // Nearly every Predict market earns yield on what is locked in it: the exceptions are what is worth a tag.
  if (row.yield_bearing === false) tags.push(tag("不生息", "Predict 多数市场锁仓的资金会生息，这个市场不生息：持有到结算期间没有这部分收益"));
  return tags;
}

/** Where resolution is under way, as far as each venue says. */
function resolvingNote(row) {
  if (row.predict_resolving && row.poly_resolving) return "两边都已有结果被提议，正在结算流程中";
  if (row.poly_resolving) return "Polymarket 上已有结果被提议（UMA 提议或争议中），Predict 这边可能还在正常交易，价格多半已在反映结果";
  return "Predict 上已有结果被提议，正在结算流程中";
}

/**
 * The name a market goes by on its Predict page, where one page lists several
 * (a candidate, a team, a price line): what to look for after following the link.
 */
export function predictLabelOf(row) {
  if (current === "zh" && row.label_zh) return row.label_zh;
  return row.label ?? null;
}
