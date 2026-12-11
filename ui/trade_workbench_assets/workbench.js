const LABELS = {
  zh: {
    layout: "复位布局", fit: "回到最新", chart: "K 线", execution: "订单与成交", orders: "订单", fills: "成交",
    grouped: "按单汇总", buy: "买入", sell: "卖出", side: "方向", price: "价格", quantity: "数量", time: "时间",
    fee: "费用", source: "来源", mode: "模式", instance: "实例", state: "状态", orderId: "订单标识", fillId: "成交标识",
    groupTime: "首笔成交时间", groupPrice: "数量加权均价", groupQuantity: "累计数量", members: "组成的逐笔成交",
    noCandles: "当前范围无已核实的 K 线。仍可查看订单和成交。", noRows: "当前范围无记录。", noDetails: "选择图点或记录查看详情。",
    limitations: "当前成交窗口未完整载入，暂不按单汇总。", technical: "来源与标识", pageBack: "较早记录", pageNext: "后续记录",
    none: "未提供", unitUnknown: "单位未提供", width: "拖动改变图表宽度", height: "拖动改变图表高度", xr: "时间轴", yr: "价格轴",
    zoomIn: "放大", zoomOut: "缩小", panHint: "拖动图内平移。滚轮缩放时间，Shift + 滚轮缩放价格。",
    simulated: "模拟成交", gap: "行情缺口", open: "开盘", high: "最高", low: "最低", close: "收盘", volume: "成交量", approx: "约",
    find: "筛选当前页订单或成交编号", marketOnly: "仅市场行情；不含策略订单或成交", quality: "来源质量",
    partial: "部分覆盖", orderUnknown: "同时间戳开/收顺序未确认", marketEmpty: "当前范围无可用市场 K 线。可切换记录检查来源与质量。",
  },
  en: {
    layout: "Reset layout", fit: "Latest", chart: "Candlesticks", execution: "Orders and fills", orders: "Orders", fills: "Trades",
    grouped: "Grouped by order", buy: "Buy", sell: "Sell", side: "Side", price: "Price", quantity: "Quantity", time: "Time",
    fee: "Fee", source: "Source", mode: "Mode", instance: "Instance", state: "Status", orderId: "Order ID", fillId: "Fill ID",
    groupTime: "First fill time", groupPrice: "Quantity-weighted average price", groupQuantity: "Total quantity", members: "Individual fills in this group",
    noCandles: "No verified candlesticks in this scope. Orders and fills are available below.", noRows: "No records in this scope.",
    noDetails: "Select a chart marker or record to view details.", limitations: "The fill window is incomplete. Grouping is unavailable.",
    technical: "Source and identifiers", pageBack: "Earlier records", pageNext: "Later records", none: "Unavailable", unitUnknown: "Unit unavailable",
    width: "Drag to resize chart width", height: "Drag to resize chart height", xr: "Time axis", yr: "Price axis", zoomIn: "Zoom in", zoomOut: "Zoom out",
    panHint: "Drag the plot to pan. Scroll to zoom time, or hold Shift to zoom price.", simulated: "Simulated fill", gap: "Market data gap",
    open: "Open", high: "High", low: "Low", close: "Close", volume: "Volume", approx: "Approx.",
    find: "Filter loaded order or fill IDs", marketOnly: "Market data only; no strategy orders or fills", quality: "Source quality",
    partial: "Partial coverage", orderUnknown: "Same-timestamp open/close order unconfirmed", marketEmpty: "No market candles in this scope. Switch to records to inspect source quality.",
  },
};

const SVG = "http://www.w3.org/2000/svg";
const DEFAULT_SIZE = { share: .73, height: 0 };
const ROW_LIMIT = 30;
const COLORS = { buy: "#57d29f", sell: "#f07577", gold: "#f6aa36", grid: "#2d3238" };
const GUIDE = "#79818b";
let clipSerial = 0;
const clamp = (value, low, high) => Math.min(high, Math.max(low, value));
const sd = (label) => ({ BUY: label.buy, SELL: label.sell });

function element(tag, text, className) {
  const el = document.createElement(tag);
  if (text !== null && text !== undefined) el.textContent = String(text);
  if (className) el.className = className;
  return el;
}

function graphic(tag, attrs, text) {
  const el = document.createElementNS(SVG, tag);
  for (const [name, value] of Object.entries(attrs)) el.setAttribute(name, value);
  if (text !== undefined) el.textContent = String(text);
  return el;
}

function setPairs(target, pairs) {
  target.replaceChildren(...pairs.flatMap(([name, value]) => [element("dt", name), element("dd", value)]));
}

function scale(min, max, low, high) {
  return value => low + (value - min) / (max - min) * (high - low);
}

function formatFraction(value, unit, label) {
  return value === undefined || value === null || value === "" ? label.none : `${value} ${unit || `(${label.unitUnknown})`}`;
}

function formatUtc(ms, span) {
  const date = new Date(ms);
  if (!Number.isFinite(date.valueOf())) return "–";
  const text = date.toISOString();
  return span >= 86400000 ? text.slice(5, 10) + " " + text.slice(11, 16) : text.slice(11, span < 15000 ? 23 : span < 600000 ? 19 : 16);
}

function baseViewport(series, fills) {
  if (!series?.candles?.length) return null;
  const rows = series.candles;
  let lo = Math.min(...rows.map(bar => Number(bar.low)));
  let hi = Math.max(...rows.map(bar => Number(bar.high)));
  let x0 = rows[0].opened_ms;
  let x1 = Math.max(rows.at(-1).close_ms + 1, series.gaps?.at(-1)?.[1] || 0);
  for (const fill of fills) {
    if (Number.isFinite(fill.x)) {
      x0 = Math.min(x0, fill.x);
      x1 = Math.max(x1, fill.x);
    }
    lo = Math.min(lo, Number(fill.price));
    hi = Math.max(hi, Number(fill.price));
  }
  const pad = (hi - lo || Math.abs(lo) / 100 || 0.001) * .09;
  return { x0, x1, y0: lo - pad, y1: hi + pad };
}

function persistedLayout(key) {
  try {
    const value = JSON.parse(localStorage.getItem(key));
    if (Number.isFinite(value?.share) && Number.isFinite(value?.height)) {
      return { share: clamp(value.share, 0, 1), height: value.height === 0 ? 0 : Math.max(210, value.height) };
    }
  } catch { /* Private browsing may disable persistent storage. */ }
  return { ...DEFAULT_SIZE };
}

function storeLayout(key, layout) {
  try { localStorage.setItem(key, JSON.stringify(layout)); } catch { /* Keep the current in-memory layout. */ }
}

function persistedView(key, bounds) {
  if (!bounds) return {};
  try {
    const value = JSON.parse(sessionStorage.getItem(key));
    const view = value?.view;
    if (!view || !["x0", "x1", "y0", "y1"].every(field => Number.isFinite(view[field]))
        || view.x0 >= view.x1 || view.y0 >= view.y1
        || view.x1 < bounds.x0 || view.x0 > bounds.x1) return {};
    return { view: value.follow ? { ...bounds } : view, follow: value.follow === true,
      selection: value.selection, page: Number.isInteger(value.page) ? Math.max(0, value.page) : 0,
      query: typeof value.query === "string" ? value.query : "",
      tab: ["fills", "orders", "grouped"].includes(value.tab) ? value.tab : "fills" };
  } catch { return {}; }
}

function storeView(key, state) {
  if (!state.view) return;
  try {
    sessionStorage.setItem(key, JSON.stringify({
      view: state.view, follow: state.follow, selection: state.selection, tab: state.tab, page: state.page, query: state.query,
    }));
  } catch { /* Keep the in-memory view when storage is unavailable. */ }
}

function makeRoot(root) {
  root.innerHTML = `
    <div class="tw-context" hidden></div>
    <div class="tw-grid">
      <section class="tw-chart-pane" tabindex="-1">
        <div class="tw-toolbar"><h3 class="tw-heading tw-chart-title"></h3><div class="tw-zoom-controls"></div><button class="tw-button tw-reset-layout" type="button"></button></div>
        <div class="tw-bar-line" aria-live="off"></div><div class="tw-plot-area"><svg class="tw-plot" role="group" tabindex="0"></svg><div class="tw-tooltip" role="tooltip" hidden><dl></dl></div><div class="tw-empty" hidden></div></div>
        <div class="tw-legend"></div><p class="tw-info"></p>
        <button class="tw-divider" role="separator" aria-orientation="vertical" type="button" data-grip="divider"></button>
        <button class="tw-outer-left" role="separator" aria-orientation="vertical" type="button" data-grip="left"></button>
        <button class="tw-top" role="separator" aria-orientation="horizontal" type="button" data-grip="top"></button>
        <button class="tw-bottom" role="separator" aria-orientation="horizontal" type="button" data-grip="bottom"></button>
      </section>
      <section class="tw-orders-pane">
        <div class="tw-toolbar tw-tabs"><h3 class="tw-heading tw-order-title"></h3></div>
        <input type="search" class="tw-search"><p class="tw-limit" hidden></p><div class="tw-data-scroll"><table class="tw-table"></table></div>
        <div class="tw-pages"></div><div class="tw-detail" aria-live="polite"></div>
      </section>
    </div>`;
}

export default function (component) {
  const { data, parentElement } = component;
  const root = parentElement.querySelector(".trade-workbench");
  if (!data || !root) return;
  if (!root.querySelector(".tw-grid")) makeRoot(root);
  const get = (name) => root.querySelector(name);
  const label = LABELS[data.locale] || LABELS.zh;
  const market = data.market;
  const series = data.series;
  const marketOnly = data.market_only === true;
  root.dataset.marketOnly = String(marketOnly);
  get(".tw-orders-pane").hidden = marketOnly;
  const fillMap = new Map(data.fills.map(fill => [fill.id, fill]));
  const fullView = baseViewport(series, data.fills);
  const graphKey = series?.candles?.length ? `${series.interval_ms}:${series.candles[0].opened_ms}:${series.candles.at(-1).opened_ms}` : "empty";
  const storageKey = `myrmeon:trade-layout:v1:${data.layout_key}`;
  const viewKey = `myrmeon:trade-view:v1:${data.layout_key}`;
  const freshView = !root.workbench || root.workbench.key !== data.layout_key;
  if (freshView) {
    root.workbench = { key: data.layout_key, layout: persistedLayout(storageKey), graphKey, view: fullView && { ...fullView },
      tab: data.fills.length || !data.events.length ? "fills" : "orders", page: 0, query: "",
      follow: true, selection: null, activePanel: false, ...persistedView(viewKey, fullView) };
  }
  const state = root.workbench;
  if (state.graphKey !== graphKey) {
    state.graphKey = graphKey;
    if (fullView && (state.follow || !state.view)) state.view = { ...fullView };
  }
  if (state.tab === "grouped" && !data.fill_coverage) state.tab = "fills";
  if (freshView && state.selection?.tab === state.tab) {
    const records = state.tab === "grouped" ? data.groups.slice().reverse() :
      state.tab === "orders" ? data.events : data.fills.slice().reverse();
    const index = records.findIndex(record => record.id === state.selection.id);
    if (index >= 0 && state.page === 0) state.page = Math.floor(index / ROW_LIMIT);
  }
  const table = get(".tw-table");
  const scroll = get(".tw-data-scroll");
  const svg = get(".tw-plot");
  if (!root.clipName) root.clipName = `myrmeon-trade-extent-${++clipSerial}`;
  const pane = get(".tw-chart-pane");
  const tip = get(".tw-tooltip");
  let frame = null;
  let pointer = null;
  let chartGeometry = null;

  function displaySide(value) { return sd(label)[value] || label.none; }
  function statusName(value) {
    const zh = data.locale === "zh";
    const names = {APPROVED: zh ? "已批准" : "Approved", FILLED: zh ? "已成交" : "Filled",
      FILL: zh ? "成交" : "Fill", PARTIALLY_FILLED: zh ? "部分成交" : "Partially filled",
      CANCELED: zh ? "已撤单" : "Cancelled", REJECTED: zh ? "已拒绝" : "Rejected"};
    return names[value] || value || label.none;
  }
  function priceText(item) { return `${item.approximate ? `${label.approx} ` : ""}${formatFraction(item.price, market.price_unit, label)}`; }
  function quantityText(item) { return formatFraction(item.quantity, market.quantity_unit, label); }
  function activate(value = true) { state.activePanel = value; pane.dataset.selected = String(value); }
  function grouped() { return state.tab === "grouped"; }
  function chartPoints() { return grouped() ? data.groups : data.fills; }
  function visibleRecords() {
    const records = state.tab === "orders" ? data.events : chartPoints().slice().reverse();
    return state.query ? records.filter(row => [row.order_id, row.reference, row.id]
      .some(value => String(value || "").toLowerCase().includes(state.query))) : records;
  }

  function callPlot() {
    if (frame !== null) return;
    frame = requestAnimationFrame(() => { frame = null; drawPlot(); });
  }

  function applyLayout() {
    const width = root.getBoundingClientRect().width;
    const stacked = width < 715 || marketOnly;
    const maxHeight = Math.max(325, Math.min(1150, window.innerHeight - 170));
    const height = state.layout.height ? clamp(state.layout.height, 230, maxHeight) :
      clamp(window.innerHeight - (stacked ? 430 : 425), stacked ? 305 : 350, maxHeight);
    root.dataset.stacked = String(stacked);
    const visibleShare = stacked ? 1 : clamp(state.layout.share, 260 / width, 1 - 280 / width);
    root.style.setProperty("--split", `${visibleShare * 100}%`);
    root.style.setProperty("--plot-height", `${height}px`);
    root.dataset.split = visibleShare.toFixed(4);
    root.dataset.height = String(height);
    for (const handle of pane.querySelectorAll("[data-grip]")) {
      const vertical = ["divider", "left"].includes(handle.dataset.grip);
      handle.setAttribute("aria-label", vertical ? label.width : label.height);
      handle.setAttribute("aria-valuemin", String(vertical ? 0 : 230));
      handle.setAttribute("aria-valuemax", String(vertical ? 100 : maxHeight));
      handle.setAttribute("aria-valuenow", String(vertical ? Math.round(visibleShare * 100) : height));
      handle.setAttribute("aria-valuetext", vertical ? `${Math.round(visibleShare * 100)}%` : `${height}px`);
    }
    callPlot();
  }

  function button(text, fn, cls = "tw-button", accessible = text) {
    const out = element("button", text, cls);
    out.type = "button";
    out.setAttribute("aria-label", accessible);
    out.onclick = fn;
    return out;
  }

  function selectPoint(point, fromChart) {
    if (!point) return;
    const tab = point.fills ? "grouped" : "fills";
    state.selection = { tab, id: point.id };
    state.follow = false;
    state.pinTip = fromChart;
    if (fromChart || state.tab !== "orders") {
      state.tab = tab;
      state.query = "";
      get(".tw-search").value = "";
      const index = visibleRecords().findIndex(fill => fill.id === point.id);
      state.page = Math.max(0, Math.floor(index / ROW_LIMIT));
    }
    revealPoint(point);
    drawTable(true);
    callPlot();
  }

  function revealPoint(point) {
    if (!state.view || !fullView || !Number.isFinite(point?.x)) return;
    const price = Number(point.price);
    const transforms = [["x0", "x1", point.x], ["y0", "y1", price]];
    for (const [low, high, value] of transforms) {
      if (value < state.view[low] || value > state.view[high]) {
        const size = state.view[high] - state.view[low];
        state.view[low] = value - size * .5;
        state.view[high] = value + size * .5;
      }
    }
    constrain();
  }

  function groupOf(fill) { return data.groups.find(group => group.fills.includes(fill.id)); }
  function orderFills(id) { return data.fills.filter(fill => fill.order_id && fill.order_id === id); }

  function selectRecord(record) {
    if (state.tab !== "orders") { selectPoint(record, false); return; }
    const official = record.fill_id && fillMap.get(record.fill_id);
    if (official) { selectPoint(official, false); return; }
    state.selection = { tab: "orders", id: record.id };
    state.pinTip = false;
    const linked = orderFills(record.order_id)[0];
    if (linked) revealPoint(linked);
    drawTable();
    callPlot();
  }

  function selectedPoint() {
    const selected = state.selection;
    if (!selected || selected.tab === "orders") return null;
    const fill = fillMap.get(selected.id);
    if (grouped()) return data.groups.find(item => item.id === selected.id) || (fill && groupOf(fill));
    return fill || null;
  }

  function details() {
    const selected = state.selection;
    const view = get(".tw-detail");
    view.replaceChildren();
    if (!selected) return;
    const item = selected.tab === "orders" ? data.events.find(i => i.id === selected.id) :
      selected.tab === "grouped" ? data.groups.find(i => i.id === selected.id) : fillMap.get(selected.id);
    if (!item) { view.append(element("span", label.noDetails)); return; }
    const simulation = selected.tab !== "orders" && ["PAPER", "BACKTEST"].includes(String(market.mode).toUpperCase());
    const lines = [[label.mode, simulation ? `${market.mode} · ${label.simulated}` : market.mode],
      [label.side, displaySide(item.side)],
      [item.fills ? label.groupPrice : label.price, priceText(item)], [item.fills ? label.groupQuantity : label.quantity, quantityText(item)],
      [item.fills ? label.groupTime : label.time, item.time || label.none]];
    if (item.state) lines.push([label.state, statusName(item.state)]);
    if (item.fee !== null && item.fee !== undefined) lines.push([label.fee, formatFraction(item.fee, item.fee_unit, label)]);
    const list = element("dl");
    setPairs(list, lines);
    view.append(list);
    const refs = element("details");
    const facts = element("dl");
    const technical = [[label.orderId, item.order_id || label.none], [label.instance, market.instance]];
    if (selected.tab === "fills") technical.push([label.fillId, item.reference || item.id]);
    if (item.source) technical.push([label.source, item.source]);
    setPairs(facts, technical);
    refs.append(element("summary", label.technical), facts);
    view.append(refs);
    const members = item.fills?.map(id => fillMap.get(id)) || (selected.tab === "orders" ? orderFills(item.order_id) : []);
    if (members.length) {
      const children = element("details");
      children.open = true;
      const list = element("ul");
      for (const fill of members.filter(Boolean)) {
        const row = element("li");
        row.append(button(`${fill.time} · ${priceText(fill)} · ${quantityText(fill)}`, () => selectPoint(fill, true)));
        list.append(row);
      }
      children.append(element("summary", `${label.members} (${members.length})`), list);
      view.append(children);
    }
  }

  function drawTable(scrollToSelection = false) {
    const tabs = get(".tw-tabs");
    tabs.replaceChildren();
    tabs.setAttribute("aria-label", label.execution);
    for (const name of ["orders", "fills", "grouped"]) {
      if (name === "grouped" && !data.fill_coverage) continue;
      const control = button(label[name], () => { state.tab = name; state.page = 0; state.pinTip = false; drawTable(); callPlot(); });
      control.setAttribute("aria-pressed", String(state.tab === name));
      control.disabled = name === "grouped" && !data.fill_coverage;
      tabs.append(control);
    }
    const limit = get(".tw-limit");
    limit.hidden = data.fill_coverage || !data.fills.length;
    limit.textContent = label.limitations;
    const records = visibleRecords();
    const pages = Math.max(1, Math.ceil(records.length / ROW_LIMIT));
    state.page = clamp(state.page, 0, pages - 1);
    const hasOrders = state.tab === "orders";
    const header = element("thead");
    const titles = element("tr");
    const cols = [label.time, hasOrders ? label.state : label.side, label.price, label.quantity];
    for (const heading of cols) { const th = element("th", heading); th.scope = "col"; titles.append(th); }
    header.append(titles);
    const rows = element("tbody");
    let current;
    for (const record of records.slice(state.page * ROW_LIMIT, (state.page + 1) * ROW_LIMIT)) {
      const line = element("tr");
      line.dataset.eventId = record.id;
      line.dataset.side = record.side || "";
      const point = selectedPoint();
      const chosen = state.selection?.id === record.id || (hasOrders && point && record.fill_id === point.id);
      line.setAttribute("aria-selected", String(chosen));
      if (chosen) current = line;
      line.onclick = () => selectRecord(record);
      const first = element("td");
      const control = button(record.time?.slice(11, 23) || label.none,
        (event) => { event.stopPropagation(); selectRecord(record); }, "tw-table-button",
        [record.time || label.none, hasOrders ? record.state : displaySide(record.side), priceText(record), quantityText(record)].join(" · "));
      first.append(control);
      line.append(first, element("td", hasOrders ? statusName(record.state) : displaySide(record.side), hasOrders ? "" : "tw-side"),
        element("td", priceText(record)), element("td", quantityText(record)));
      rows.append(line);
    }
    if (!records.length) {
      const tr = element("tr"); const empty = element("td", label.noRows); empty.colSpan = cols.length;
      tr.append(empty); rows.append(tr);
    }
    table.replaceChildren(header, rows);
    const pager = get(".tw-pages");
    pager.replaceChildren();
    if (pages > 1) {
      const back = button("‹", () => { state.page--; drawTable(true); }, "tw-button", hasOrders ? label.pageBack : label.pageNext);
      const next = button("›", () => { state.page++; drawTable(true); }, "tw-button", hasOrders ? label.pageNext : label.pageBack);
      back.disabled = !state.page;
      next.disabled = state.page + 1 === pages;
      pager.append(back, element("span", `${state.page + 1} / ${pages}`), next);
    }
    if (scrollToSelection && current) {
      const dy = current.getBoundingClientRect().top - scroll.getBoundingClientRect().top - scroll.clientHeight / 2;
      scroll.scrollTop += dy;
    } else if (scrollToSelection) scroll.scrollTop = 0;
    details();
    storeView(viewKey, state);
  }

  function tooltip(point, x, y, candle = false) {
    const pairs = candle ? [[label.open, formatFraction(point.open, market.price_unit, label)],
      [label.high, formatFraction(point.high, market.price_unit, label)], [label.low, formatFraction(point.low, market.price_unit, label)],
      [label.close, formatFraction(point.close, market.price_unit, label)]] :
      [[label.side, displaySide(point.side)], [label.price, priceText(point)], [label.quantity, quantityText(point)], [label.time, point.time || label.none]];
    if (candle) {
      pairs.push([label.time, new Date(point.opened_ms).toISOString() + " UTC"]);
      if (point.volume !== null && point.volume !== undefined) pairs.push([label.volume, formatFraction(point.volume, market.quantity_unit, label)]);
      if (point.partial) pairs.push([label.state, label.partial]);
      if (point.order_confirmed === false) pairs.push([label.state, label.orderUnknown]);
    }
    setPairs(tip.querySelector("dl"), pairs);
    tip.hidden = false;
    tip.style.left = `${clamp(x + 10, 5, Math.max(5, svg.clientWidth - tip.offsetWidth - 5))}px`;
    tip.style.top = `${clamp(y + 9, 5, Math.max(5, svg.clientHeight - tip.offsetHeight - 5))}px`;
  }

  function preserveTip() {
    const point = selectedPoint();
    const box = chartGeometry;
    if (!state.pinTip || !point || !box) { tip.hidden = true; return; }
    const px = box.x(point.x); const py = box.y(Number(point.price));
    if (px >= box.l && px <= box.r && py >= box.t && py <= box.b) tooltip(point, px, py);
    else tip.hidden = true;
  }

  function drawPlot() {
    const view = state.view;
    const noData = !view || !series?.candles?.length;
    // SVGElement.hidden is not a reflected HTML property in every browser.
    // Set the attribute consumed by .tw-plot[hidden], so book-only replays do
    // not leave an empty SVG covering the truthful no-candles message.
    svg.toggleAttribute("hidden", noData);
    get(".tw-empty").hidden = !noData;
    get(".tw-empty").textContent = (marketOnly ? label.marketEmpty : label.noCandles) + (data.empty_reason ? ` (${data.empty_reason})` : "");
    if (noData) { svg.replaceChildren(); return; }
    storeView(viewKey, state);
    const width = svg.clientWidth;
    const height = svg.clientHeight;
    if (width <= 0 || height <= 0) return;
    const right = width - (width < 350 ? 56 : 74);
    const visibleBars = series.candles.filter(bar => bar.close_ms >= view.x0 && bar.opened_ms <= view.x1);
    const maxVolume = Math.max(0, ...visibleBars.map(bar => Number(bar.volume || 0)));
    const volumeHeight = maxVolume > 0 ? Math.max(44, height * .13) : 0;
    const box = { l: 7, r: Math.max(right, 65), t: 12, b: height - 35 - volumeHeight };
    const volumeBottom = height - 35;
    const x = scale(view.x0, view.x1, box.l, box.r);
    const y = scale(view.y0, view.y1, box.b, box.t);
    chartGeometry = { ...box, width, height, x, y };
    svg.setAttribute("viewBox", `0 0 ${width} ${height}`);
    svg.dataset.xDomain = `${view.x0},${view.x1}`;
    svg.dataset.yDomain = `${view.y0},${view.y1}`;
    const clipName = root.clipName;
    const pathDefs = graphic("defs", {});
    const clip = graphic("clipPath", { id: clipName });
    clip.append(graphic("rect", { x: box.l, y: box.t, width: box.r - box.l, height: box.b - box.t }));
    pathDefs.append(clip);
    const plot = graphic("g", { "clip-path": `url(#${clipName})` });
    const axis = graphic("g", {});
    const volume = graphic("g", { class: "tw-volume" });
    const cross = graphic("g", { class: "tw-cross", visibility: "hidden", "pointer-events": "none" });
    cross.append(graphic("line", { x1: box.l, x2: box.r, stroke: GUIDE, "stroke-dasharray": "3 4" }),
      graphic("line", { y1: box.t, y2: box.b, stroke: GUIDE, "stroke-dasharray": "3 4" }));
    const digits = clamp(Math.ceil(-Math.log10((view.y1 - view.y0) / 5)) + 1, 0, 12);
    const number = new Intl.NumberFormat(data.locale === "en" ? "en-US" : "zh-CN", { maximumFractionDigits: digits });
    for (let i = 0; i <= 5; i++) {
      const value = view.y0 + (view.y1 - view.y0) * i / 5;
      const pos = y(value);
      plot.append(graphic("line", { x1: box.l, x2: box.r, y1: pos, y2: pos, stroke: COLORS.grid }));
      axis.append(graphic("text", { x: box.r + 5, y: pos + 4, class: "tw-axis" }, number.format(value)));
    }
    const tick = Math.max(2, Math.floor((box.r - box.l) / (view.x1 - view.x0 < 15000 ? 97 : 85)));
    for (let i = 0; i < tick; i++) {
      const value = view.x0 + (view.x1 - view.x0) * (i + .5) / tick;
      const pos = x(value);
      plot.append(graphic("line", { x1: pos, x2: pos, y1: box.t, y2: box.b, stroke: COLORS.grid }));
      axis.append(graphic("text", { x: pos, y: volumeBottom + 17, "text-anchor": "middle", class: "tw-axis" }, formatUtc(value, view.x1 - view.x0)));
    }
    axis.append(graphic("text", { x: box.r + 5, y: volumeBottom + 17, class: "tw-axis" }, market.price_unit || ""));
    axis.append(graphic("text", { x: box.l, y: height - 4, class: "tw-axis" }, "UTC"));
    for (const [start, end] of series.gaps || []) {
      plot.append(graphic("rect", { x: x(start), y: box.t, width: x(end) - x(start), height: box.b - box.t, fill: "#846c46", opacity: ".2" }));
    }
    const interval = series.interval_ms;
    const barWidth = clamp((box.r - box.l) * interval / (view.x1 - view.x0) * .66, 1, 17);
    for (const bar of visibleBars) {
      const center = x(bar.opened_ms + interval / 2);
      if (center < box.l - barWidth || center > box.r + barWidth) continue;
      const high = y(Number(bar.high)); const low = y(Number(bar.low));
      const open = y(Number(bar.open)); const close = y(Number(bar.close));
      const up = Number(bar.close) >= Number(bar.open);
      const color = up ? COLORS.buy : COLORS.sell;
      if (maxVolume > 0 && bar.volume !== null && bar.volume !== undefined && center >= box.l && center <= box.r) {
        const volumePixels = Math.max(0, Number(bar.volume) / maxVolume * (volumeHeight - 9));
        volume.append(graphic("rect", { x: center - barWidth / 2, y: volumeBottom - volumePixels,
          width: barWidth, height: volumePixels, fill: color, opacity: .45 }));
      }
      const candle = graphic("g", { opacity: bar.partial || bar.close_ms >= series.as_of_ms ? .54 : 1 });
      candle.dataset.partial = String(bar.partial === true);
      candle.dataset.orderConfirmed = String(bar.order_confirmed !== false);
      candle.dataset.candleOpen = String(bar.opened_ms);
      candle.onpointerenter = () => { if (!pointer) tooltip(bar, center, Math.max(box.t, high), true); };
      candle.onpointerleave = preserveTip;
      candle.append(graphic("line", { x1: center, x2: center, y1: high, y2: low, stroke: color }),
        graphic("rect", { x: center - barWidth / 2, y: Math.min(open, close), width: barWidth, height: Math.max(1, Math.abs(open - close)), fill: up ? "none" : color, stroke: color }));
      plot.append(candle);
    }
    const selected = selectedPoint();
    const selectedOrder = state.selection?.tab === "orders" ? data.events.find(event => event.id === state.selection.id)?.order_id : null;
    const points = chartPoints().filter(point => Number.isFinite(point.x));
    const picked = [];
    for (const point of points) {
      const px = x(point.x); const py = y(Number(point.price));
      if (px < box.l || px > box.r || py < box.t || py > box.b) continue;
      const side = point.side === "BUY";
      const color = side ? COLORS.buy : COLORS.sell;
      const highlighted = selected?.id === point.id || (selectedOrder && point.order_id === selectedOrder);
      const marker = graphic("path", { d: side ? "M0,-12 L-6,-2 L6,-2 Z" : "M0,12 L-6,2 L6,2 Z",
        transform: `translate(${px} ${py})`, fill: color, class: "tw-point", role: "button", tabindex: 0,
        "aria-label": [displaySide(point.side), priceText(point), quantityText(point), point.time].join(" · "),
        stroke: highlighted ? COLORS.gold : "#151715", "stroke-width": highlighted ? 2 : 1 });
      marker.dataset.tradeId = point.id;
      marker.onclick = (event) => { event.stopPropagation(); selectPoint(point, true); tooltip(point, px, py); };
      marker.onpointerdown = event => event.stopPropagation();
      marker.onpointerenter = () => tooltip(point, px, py);
      marker.onpointerleave = preserveTip;
      marker.onfocus = () => tooltip(point, px, py);
      marker.onblur = preserveTip;
      marker.onkeydown = (event) => { if (["Enter", " "].includes(event.key)) { event.preventDefault(); selectPoint(point, true); } };
      if (highlighted) picked.push(marker);
      else plot.append(marker);
    }
    plot.append(...picked);
    if (selected && picked.length) {
      const px = x(selected.x); const py = y(Number(selected.price));
      plot.prepend(graphic("line", { x1: px, x2: px, y1: box.t, y2: box.b, stroke: GUIDE, "stroke-dasharray": "3 4" }),
        graphic("line", { x1: box.l, x2: box.r, y1: py, y2: py, stroke: GUIDE, "stroke-dasharray": "3 4" }));
    }
    const yHit = graphic("rect", { x: box.r, y: box.t, width: width - box.r, height: box.b - box.t, fill: "transparent", class: "tw-axis-hit-y", "data-axis": "y" });
    const xHit = graphic("rect", { x: box.l, y: box.b, width: box.r - box.l, height: height - box.b, fill: "transparent", class: "tw-axis-hit-x", "data-axis": "x" });
    if (maxVolume > 0) {
      volume.prepend(graphic("line", { x1: box.l, x2: box.r, y1: box.b + 1, y2: box.b + 1, stroke: COLORS.grid }));
      axis.append(graphic("text", { x: box.r + 5, y: volumeBottom - 6, class: "tw-axis" }, label.volume));
    }
    svg.replaceChildren(pathDefs, plot, volume, axis, cross, yHit, xHit);
    describeBar(visibleBars.at(-1));
    preserveTip();
  }

  function describeBar(bar) {
    const readout = get(".tw-bar-line");
    if (!bar) { readout.replaceChildren(); return; }
    const values = [[label.open, bar.open], [label.high, bar.high], [label.low, bar.low],
      [label.close, bar.close], [label.volume, bar.volume], [label.state, bar.partial ? label.partial : null],
      [label.state, bar.order_confirmed === false ? label.orderUnknown : null]];
    readout.replaceChildren(...values.filter(([, value]) => value !== null && value !== undefined).map(([name, value]) => {
      const item = element("span", name + " ");
      item.append(element("strong", value));
      return item;
    }));
  }

  function constrain() {
    if (!fullView || !state.view) return;
    for (const [low, high] of [["x0", "x1"], ["y0", "y1"]]) {
      const size = state.view[high] - state.view[low];
      // Leave room for deliberate movement while keeping a path back to the loaded range.
      state.view[low] = clamp(state.view[low], fullView[low] - size * .8, fullView[high] - size * .2);
      state.view[high] = state.view[low] + size;
    }
  }

  function zoom(axis, factor, anchor = .5) {
    if (!state.view || !fullView) return;
    state.follow = false;
    const low = `${axis}0`; const high = `${axis}1`;
    const total = fullView[high] - fullView[low];
    const span = state.view[high] - state.view[low];
    const next = clamp(span * factor, axis === "x" ? Math.min(total, 1000) : total / 3000, total * 5);
    state.view[low] += (span - next) * anchor;
    state.view[high] = state.view[low] + next;
    constrain();
    tip.hidden = true;
    callPlot();
  }

  const handlers = new AbortController();
  function bind(el, type, fn, passive = true) { el.addEventListener(type, fn, { signal: handlers.signal, passive }); }

  bind(svg, "wheel", event => {
    if (!chartGeometry || !state.view) return;
    event.preventDefault();
    const pos = svg.getBoundingClientRect();
    const axis = event.target.dataset.axis === "y" || event.shiftKey ? "y" : "x";
    const box = chartGeometry;
    const anchor = axis === "y" ? (box.b - (event.clientY - pos.top)) / (box.b - box.t) :
      ((event.clientX - pos.left) - box.l) / (box.r - box.l);
    zoom(axis, Math.exp(clamp(event.deltaY, -600, 600) * .0018), clamp(anchor, 0, 1));
  }, false);

  bind(svg, "pointerdown", event => {
    if (event.button !== 0 || !state.view || !chartGeometry || event.target.closest(".tw-point")) return;
    state.follow = false;
    pointer = { id: event.pointerId, x: event.clientX, y: event.clientY, view: { ...state.view }, axis: event.target.dataset.axis };
    svg.setPointerCapture(event.pointerId);
    svg.dataset.panning = "true";
    tip.hidden = true;
  });
  bind(svg, "pointermove", event => {
    if (!chartGeometry) return;
    const box = chartGeometry;
    if (!pointer) {
      const rect = svg.getBoundingClientRect();
      const gx = event.clientX - rect.left; const gy = event.clientY - rect.top;
      const cross = svg.querySelector(".tw-cross");
      if (!cross || gx < box.l || gx > box.r || gy < box.t || gy > box.b) {
        cross?.setAttribute("visibility", "hidden");
        return;
      }
      cross.setAttribute("visibility", "visible");
      for (const attr of ["y1", "y2"]) cross.children[0].setAttribute(attr, gy);
      for (const attr of ["x1", "x2"]) cross.children[1].setAttribute(attr, gx);
      const time = state.view.x0 + (state.view.x1 - state.view.x0) * (gx - box.l) / (box.r - box.l);
      const bar = series?.candles.find(row => row.opened_ms <= time && row.close_ms >= time);
      if (bar) describeBar(bar);
      return;
    }
    if (event.pointerId !== pointer.id) return;
    if (pointer.axis !== "y") {
      const shift = (pointer.x - event.clientX) / (box.r - box.l) * (pointer.view.x1 - pointer.view.x0);
      state.view.x0 = pointer.view.x0 + shift; state.view.x1 = pointer.view.x1 + shift;
    }
    if (pointer.axis !== "x") {
      const shift = (event.clientY - pointer.y) / (box.b - box.t) * (pointer.view.y1 - pointer.view.y0);
      state.view.y0 = pointer.view.y0 + shift; state.view.y1 = pointer.view.y1 + shift;
    }
    constrain(); callPlot();
  });
  bind(svg, "pointerleave", () => svg.querySelector(".tw-cross")?.setAttribute("visibility", "hidden"));
  for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) bind(svg, type, () => { pointer = null; svg.dataset.panning = "false"; });
  bind(svg, "dblclick", event => { if (!event.target.closest(".tw-point") && fullView) { state.view = { ...fullView }; callPlot(); } });
  bind(svg, "keydown", event => {
    if (["+", "-"].includes(event.key)) { event.preventDefault(); zoom(event.shiftKey ? "y" : "x", event.key === "+" ? .8 : 1.25); }
  }, false);

  bind(root, "pointerdown", event => activate(pane.contains(event.target)));
  bind(pane, "focusin", () => activate());
  for (const handle of pane.querySelectorAll("[data-grip]")) {
    const grip = handle.dataset.grip;
    const vertical = grip === "divider" || grip === "left";
    let anchor = null;
    bind(handle, "pointerdown", event => {
      if (event.button !== 0) return;
      anchor = { x: event.clientX, y: event.clientY, layout: { share: Number(root.dataset.split), height: Number(root.dataset.height) } };
      handle.setPointerCapture(event.pointerId);
      activate();
      event.preventDefault();
    }, false);
    bind(handle, "pointermove", event => {
      if (!anchor) return;
      if (vertical) {
        const width = root.clientWidth;
        const signed = (event.clientX - anchor.x) * (grip === "left" ? -1 : 1);
        state.layout.share = clamp(anchor.layout.share + signed / width, 260 / width, 1 - 280 / width);
      } else {
        state.layout.height = Math.max(210, anchor.layout.height + (event.clientY - anchor.y) * (grip === "top" ? -1 : 1));
      }
      applyLayout();
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) bind(handle, type, () => {
      if (anchor) { storeLayout(storageKey, state.layout); anchor = null; }
    });
    bind(handle, "keydown", event => {
      if (event.key === "Home") { state.layout = { ...DEFAULT_SIZE }; }
      else if (vertical && ["ArrowLeft", "ArrowRight"].includes(event.key)) {
        const sign = event.key === "ArrowLeft" ? -1 : 1;
        state.layout.share = clamp(state.layout.share + sign * .02, 260 / root.clientWidth, 1 - 280 / root.clientWidth);
      } else if (!vertical && ["ArrowUp", "ArrowDown"].includes(event.key)) {
        state.layout.height = Math.max(230, Number(root.dataset.height) + (event.key === "ArrowUp" ? -12 : 12));
      } else return;
      event.preventDefault(); storeLayout(storageKey, state.layout); applyLayout();
    }, false);
  }
  get(".tw-context").title = market.instance;
  get(".tw-context").textContent = [market.instrument, market.venue, market.mode].filter(Boolean).join(" · ");
  const layout = get(".tw-reset-layout");
  layout.textContent = label.layout;
  layout.onclick = () => { state.layout = { ...DEFAULT_SIZE }; storeLayout(storageKey, state.layout); applyLayout(); };
  get(".tw-chart-title").textContent = label.chart;
  const search = get(".tw-search");
  search.value = state.query;
  search.placeholder = label.find;
  search.setAttribute("aria-label", label.find);
  search.oninput = () => { state.query = search.value.trim().toLowerCase(); state.page = 0; drawTable(true); };
  const controls = get(".tw-zoom-controls");
  controls.replaceChildren();
  for (const axis of ["x", "y"]) for (const [direction, factor] of [["−", 1.25], ["+", .8]]) {
    const describe = `${axis === "x" ? label.xr : label.yr} · ${factor < 1 ? label.zoomIn : label.zoomOut}`;
    controls.append(button(`${axis.toUpperCase()}${direction}`, () => zoom(axis, factor), "tw-button", describe));
  }
  controls.append(button(label.fit, () => {
    state.follow = true;
    state.page = 0;
    if (fullView) { state.view = { ...fullView }; callPlot(); }
    drawTable(true);
  }));
  if (marketOnly) get(".tw-legend").replaceChildren(element("span", label.marketOnly));
  else get(".tw-legend").replaceChildren(element("span", `▲ ${label.buy}`, "tw-buy"), element("span", `▼ ${label.sell}`, "tw-sell"));
  const quality = data.quality || {};
  get(".tw-info").textContent = [quality.status ? `${label.quality}: ${quality.status}` : "",
    quality.edge_bars_partial ? label.partial : "", quality.order_confirmed === false ? label.orderUnknown : "",
    ...(quality.issues || [])].filter(Boolean).join(" · ");
  get(".tw-zoom-controls").title = label.panHint;
  get(".tw-plot").setAttribute("aria-label", `${label.chart} · ${label.panHint}`);
  activate(state.activePanel);
  drawTable();
  applyLayout();
  bind(window, "resize", applyLayout);
  const resize = new ResizeObserver(applyLayout);
  resize.observe(root);
  return () => { handlers.abort(); resize.disconnect(); if (frame !== null) cancelAnimationFrame(frame); };
}
