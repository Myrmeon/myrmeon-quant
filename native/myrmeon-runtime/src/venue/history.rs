use super::VenueConfig;
use myrmeon_core::error::{EconError, Result};
use myrmeon_core::event::{Level, VenueReport, VenueReportKind};
use myrmeon_core::fixed::{Price, Qty};
use myrmeon_core::ids::{Digest, InstrumentId, Product, Side};
use myrmeon_core::json::Json;
use myrmeon_core::simulation::{validate_book, SimVenueState, LIQUIDITY_MODEL};
use myrmeon_platform::durable::{DurableLog, Record};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct VenueTerminalWitness {
    pub report: VenueReport,
    pub cumulative_qty: Qty,
    pub product: Product,
}

fn history_path(tape: &Path) -> PathBuf {
    let mut path = tape.as_os_str().to_owned();
    path.push(".market-journal");
    PathBuf::from(path)
}

fn invalid(detail: impl std::fmt::Display) -> EconError {
    EconError::InvalidInput(format!("simulated market journal: {detail}"))
}

fn read_records(path: &Path) -> Result<Vec<Record>> {
    DurableLog::read_verified(path).map_err(invalid)
}

fn anchor(row: &Json, trades: &[Record], previous: usize) -> Result<usize> {
    let prefix = usize::try_from(row.int_field("trade_prefix")?).map_err(invalid)?;
    if prefix < previous || prefix > trades.len() {
        return Err(invalid("trade prefix outside tape"));
    }
    let digest = if prefix == 0 {
        Digest::ZERO
    } else {
        trades[prefix - 1].digest
    };
    if row.str_field("trade_digest")? != digest.hex() {
        return Err(invalid("trade prefix digest mismatch"));
    }
    Ok(prefix)
}

fn append(log: &mut DurableLog, tape: &DurableLog, row: Json) -> Result<()> {
    let row = row
        .set("trade_prefix", Json::int(tape.last_sequence() as i64))
        .set("trade_digest", Json::str(tape.last_digest().hex()));
    log.append(&row, true).map_err(invalid)?;
    Ok(())
}

pub(super) struct MarketImage {
    generation: u64,
    sequence: u64,
    instrument: InstrumentId,
    bids: Vec<Level>,
    asks: Vec<Level>,
    last_price: Option<Price>,
    reference: Option<Digest>,
    new_baseline: bool,
}

impl MarketImage {
    pub(super) fn parse(message: &Json, instrument: &InstrumentId) -> Result<Self> {
        let side = |field| {
            message
                .get(field)
                .and_then(Json::as_array)
                .ok_or_else(|| invalid("missing market side"))?
                .iter()
                .map(Level::from_json)
                .collect::<Result<Vec<_>>>()
        };
        let bids = side("bids")?;
        let asks = side("asks")?;
        validate_book(&bids, &asks)?;
        Ok(Self {
            generation: u64::try_from(
                message
                    .get("source_generation")
                    .map(|_| message.int_field("source_generation"))
                    .transpose()?
                    .unwrap_or(0),
            )
            .map_err(invalid)?,
            sequence: u64::try_from(message.int_field("seq")?).map_err(invalid)?,
            instrument: instrument.clone(),
            bids,
            asks,
            last_price: message
                .get("last_price")
                .and_then(Json::as_str)
                .map(Price::parse)
                .transpose()?,
            reference: message
                .get("execution_market_ref")
                .map(|_| {
                    message
                        .str_field("execution_market_ref")
                        .and_then(Digest::parse_hex)
                })
                .transpose()?,
            new_baseline: message
                .get("new_liquidity_baseline")
                .map(|_| message.bool_field("new_liquidity_baseline"))
                .transpose()?
                .unwrap_or(false),
        })
    }
}

#[derive(Default)]
struct MarketIndex {
    cursors: BTreeMap<InstrumentId, (u64, u64)>,
    references: BTreeMap<Digest, InstrumentId>,
    terminals: BTreeMap<String, VenueTerminalWitness>,
    terminal_order: Vec<String>,
    last_prices: BTreeMap<InstrumentId, Price>,
    legacy_trade_prefix: usize,
}

impl MarketIndex {
    fn apply_market(&mut self, venue: &mut SimVenueState, image: MarketImage) -> Result<()> {
        let cursor = (image.generation, image.sequence);
        let prior = self.cursors.insert(image.instrument.clone(), cursor);
        if prior.is_some_and(|prior| cursor <= prior) {
            return Err(invalid("recorded market cursor regression"));
        }
        let pool = venue.markets.entry(image.instrument.clone()).or_default();
        if image.new_baseline || prior.is_some_and(|prior| prior.0 != image.generation) {
            *pool = Default::default();
        }
        pool.observe(&image.bids, &image.asks)?;
        if let Some(price) = image.last_price {
            self.last_prices.insert(image.instrument.clone(), price);
            if image.instrument == venue.instrument {
                venue.last_price = Some(price);
            }
        }
        if let Some(reference) = image.reference {
            self.references.insert(reference, image.instrument);
        }
        Ok(())
    }
}

fn terminal(
    row: &Json,
    cumulative: &BTreeMap<(String, String, String), (Qty, usize)>,
    trades: &[Record],
) -> Result<VenueTerminalWitness> {
    let report = VenueReport::from_json(
        row.get("report")
            .ok_or_else(|| invalid("missing terminal report"))?,
    )?;
    let total = Qty::parse(row.str_field("cumulative_qty")?)?;
    let key = (
        report.instrument.as_str().to_owned(),
        report.client_order_id.clone(),
        report.venue_order_id.clone(),
    );
    let fills = cumulative.get(&key);
    if !report.kind.is_terminal()
        || fills.map(|(qty, _)| *qty).unwrap_or(Qty::ZERO) != total
        || (report.kind == VenueReportKind::Filled && (!total.is_positive() || report.qty > total))
        || (matches!(
            report.kind,
            VenueReportKind::Canceled | VenueReportKind::Expired
        ) && report.qty != total)
        || (report.kind == VenueReportKind::Rejected && !total.is_zero())
    {
        return Err(invalid(
            "terminal report conflicts with independent trade tape",
        ));
    }
    if report.kind == VenueReportKind::Filled {
        let trade = &trades[fills.expect("positive tape cumulative").1].payload;
        if report.native_trade_id.as_deref() != Some(trade.str_field("native_trade_id")?)
            || report.qty != Qty::parse(trade.str_field("qty")?)?
            || report.price != Price::parse(trade.str_field("price")?)?
            || report.fee != myrmeon_core::fixed::Cash::parse(trade.str_field("fee")?)?
            || report.fee_asset.as_str() != trade.str_field("fee_asset")?
            || report.time.ticks_ns != trade.int_field("at_ns")?
        {
            return Err(invalid(
                "final fill report differs from independent tape row",
            ));
        }
    }
    Ok(VenueTerminalWitness {
        report,
        cumulative_qty: total,
        product: Product::parse(row.str_field("product")?)?,
    })
}

/// Walk both verified chains in their observed order. A process death after a trade
/// append and before its terminal append still consumes the trade at the correct price.
fn restore(
    entries: &[Record],
    trades: &[Record],
    mut venue: Option<&mut SimVenueState>,
) -> Result<MarketIndex> {
    let mut index = MarketIndex::default();
    let header = entries
        .first()
        .ok_or_else(|| invalid("missing model header"))?;
    let header = &header.payload;
    if header.str_field("kind")? != "BASELINE" || header.str_field("model")? != LIQUIDITY_MODEL {
        return Err(invalid("unrecognized model header"));
    }
    let default_symbol = header.str_field("instrument")?;
    let mut previous = anchor(header, trades, 0)?;
    index.legacy_trade_prefix = previous;
    if trades[..previous]
        .iter()
        .any(|record| record.payload.get("liquidity_model").is_some())
    {
        return Err(invalid("versioned trade predates its market evidence"));
    }
    let mut cumulative = BTreeMap::new();
    for entry in entries
        .iter()
        .skip(1)
        .map(Some)
        .chain(std::iter::once(None))
    {
        let prefix = match entry {
            Some(record) => anchor(&record.payload, trades, previous)?,
            None => trades.len(),
        };
        for record in &trades[previous..prefix] {
            let trade = &record.payload;
            if trade.str_field("liquidity_model")? != LIQUIDITY_MODEL {
                return Err(invalid("trade model mismatch"));
            }
            let symbol = trade.str_field("instrument").unwrap_or(default_symbol);
            let qty = Qty::parse(trade.str_field("qty")?)?;
            let key = (
                symbol.to_owned(),
                trade.str_field("client_order_id")?.to_owned(),
                trade.str_field("venue_order_id")?.to_owned(),
            );
            let count = cumulative.entry(key).or_insert((Qty::ZERO, 0));
            count.0 = count.0.checked_add(qty)?;
            count.1 = record.sequence as usize - 1;
            if let Some(state) = venue.as_deref_mut() {
                state
                    .markets
                    .get_mut(&InstrumentId::new(symbol)?)
                    .ok_or_else(|| invalid("trade has no published market"))?
                    .consume_fill(
                        Side::parse(trade.str_field("side")?)?,
                        Price::parse(trade.str_field("price")?)?,
                        qty,
                    )?;
            }
        }
        previous = prefix;
        let Some(row) = entry.map(|record| &record.payload) else {
            break;
        };
        match row.str_field("kind")? {
            "MARKET" => {
                if let Some(state) = venue.as_deref_mut() {
                    let symbol = InstrumentId::new(row.str_field("instrument")?)?;
                    let image = MarketImage::parse(row, &symbol)?;
                    index.apply_market(state, image)?;
                }
            }
            "TERMINAL" => {
                let witness = terminal(row, &cumulative, trades)?;
                let report = &witness.report;
                if report.venue.as_str() != header.str_field("venue")?
                    || report.account.as_str() != header.str_field("account")?
                    || witness.product.as_str() != header.str_field("product")?
                {
                    return Err(invalid("terminal scope mismatch"));
                }
                if let Some(state) = venue.as_deref_mut() {
                    state.seen_client_orders.insert(
                        report.client_order_id.clone(),
                        report.venue_order_id.clone(),
                    );
                    observe_order_id(state, &report.venue_order_id)?;
                }
                index.terminal_order.push(report.client_order_id.clone());
                if index
                    .terminals
                    .insert(report.client_order_id.clone(), witness)
                    .is_some()
                {
                    return Err(invalid("duplicate terminal order identity"));
                }
            }
            _ => return Err(invalid("unknown market journal row")),
        }
    }
    Ok(index)
}

pub(super) fn observe_order_id(venue: &mut SimVenueState, id: &str) -> Result<()> {
    if let Some(suffix) = id.strip_prefix(&format!("{}o", venue.venue.as_str())) {
        let ordinal = suffix.parse::<u64>().map_err(invalid)?;
        venue.next_order_id = venue.next_order_id.max(
            ordinal
                .checked_add(1)
                .ok_or_else(|| invalid("order ID overflow"))?,
        );
    }
    Ok(())
}

/// The companion may be absent for legacy trade-only tapes. An empty witness set
/// supplies no terminal evidence. Digest/cross-tape failures are errors.
pub fn read_terminal_witness(tape_path: &Path) -> Result<Vec<VenueTerminalWitness>> {
    let path = history_path(tape_path);
    if !path.try_exists().map_err(invalid)? {
        if read_records(tape_path)?
            .iter()
            .any(|trade| trade.payload.get("liquidity_model").is_some())
        {
            return Err(invalid("missing terminal journal for versioned trade tape"));
        }
        return Ok(Vec::new());
    }
    // Read the companion first so every trade prefix it references has already been written.
    let entries = read_records(&path)?;
    let trades = read_records(tape_path)?;
    let mut index = restore(&entries, &trades, None)?;
    Ok(index
        .terminal_order
        .into_iter()
        .map(|client| index.terminals.remove(&client).expect("durable terminal"))
        .collect())
}

pub(super) struct MarketHistory {
    journal: DurableLog,
    index: MarketIndex,
}

impl MarketHistory {
    pub(super) fn open(
        config: &VenueConfig,
        tape: &DurableLog,
        venue: &mut SimVenueState,
    ) -> Result<Self> {
        let mut journal = DurableLog::open(&history_path(tape.path())).map_err(invalid)?;
        let trades = tape.read_all().map_err(invalid)?;
        if journal.records() == 0 {
            if trades
                .iter()
                .any(|r| r.payload.get("liquidity_model").is_some())
            {
                return Err(invalid("missing market history for versioned trades"));
            }
            append(
                &mut journal,
                tape,
                Json::object()
                    .set("kind", Json::str("BASELINE"))
                    .set("model", Json::str(LIQUIDITY_MODEL))
                    .set("venue", Json::str(&config.venue))
                    .set("account", Json::str(&config.account))
                    .set("product", Json::str(config.product.as_str()))
                    .set("instrument", Json::str(&config.instrument)),
            )?;
        }
        let entries = journal.read_all().map_err(invalid)?;
        let header = &entries[0].payload;
        if header.str_field("venue")? != config.venue
            || header.str_field("account")? != config.account
            || header.str_field("product")? != config.product.as_str()
            || header.str_field("instrument")? != config.instrument
        {
            return Err(invalid(
                "market history belongs to another configured domain",
            ));
        }
        Ok(Self {
            index: restore(&entries, &trades, Some(venue))?,
            journal,
        })
    }

    pub(super) fn market(
        &mut self,
        venue: &mut SimVenueState,
        tape: &DurableLog,
        message: &Json,
        image: MarketImage,
    ) -> Result<()> {
        if self
            .index
            .cursors
            .get(&image.instrument)
            .is_some_and(|prior| (image.generation, image.sequence) <= *prior)
        {
            return Ok(());
        }
        if image
            .reference
            .is_some_and(|reference| self.index.references.contains_key(&reference))
        {
            return Ok(());
        }
        let row = message
            .clone()
            .set("kind", Json::str("MARKET"))
            .set("instrument", Json::str(image.instrument.as_str()));
        append(&mut self.journal, tape, row)?;
        self.index.apply_market(venue, image)
    }

    pub(super) fn has_reference(&self, instrument: &InstrumentId, reference: Digest) -> bool {
        self.index.references.get(&reference) == Some(instrument)
    }

    pub(super) fn finish(
        &mut self,
        tape: &DurableLog,
        report: &VenueReport,
        cumulative_qty: Qty,
        product: Product,
    ) -> Result<()> {
        append(
            &mut self.journal,
            tape,
            Json::object()
                .set("kind", Json::str("TERMINAL"))
                .set("report", report.to_json())
                .set("cumulative_qty", Json::str(cumulative_qty.to_canonical()))
                .set("product", Json::str(product.as_str())),
        )?;
        self.index.terminals.insert(
            report.client_order_id.clone(),
            VenueTerminalWitness {
                report: report.clone(),
                cumulative_qty,
                product,
            },
        );
        Ok(())
    }

    pub(super) fn terminal_for(&self, client: &str) -> Option<&VenueTerminalWitness> {
        self.index.terminals.get(client)
    }
    pub(super) fn last_price(&self, instrument: &InstrumentId) -> Option<Price> {
        self.index.last_prices.get(instrument).copied()
    }
    pub(super) fn legacy_trade_prefix(&self) -> usize {
        self.index.legacy_trade_prefix
    }
}
