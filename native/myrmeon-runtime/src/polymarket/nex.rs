//! One cursor per subscribed asset. Mirrored outcomes share market sequence numbers.
//! https://docs.polymarket.com/nex/market-feed-sequencing (2026-12-14)
use myrmeon_core::json::Json;

#[derive(Clone, Debug, Default)]
pub(super) struct Cursor(Option<(String, i64)>);
impl Cursor {
    pub(super) fn accept(&mut self, row: &Json, snapshot: bool) -> Result<bool, &'static str> {
        let next = match (row.get("epoch"), row.get("seq")) {
            (None, None) => None,
            (Some(epoch), Some(seq)) => match (epoch.as_str(), seq.as_i64()) {
                (Some(e), Some(n)) if !e.is_empty() && n >= i64::from(!snapshot) => {
                    Some((e.to_owned(), n))
                }
                _ => return Err("NEX_INVALID_CURSOR"),
            },
            _ => return Err("NEX_INCOMPLETE_CURSOR"),
        };
        match (&self.0, &next) {
            (Some((e, n)), Some((f, m))) if e == f => {
                if m < n || (!snapshot && m == n) {
                    return Ok(false);
                }
                if !snapshot && n.checked_add(1) != Some(*m) {
                    return Err("NEX_SEQUENCE_GAP");
                }
            }
            (Some(_), _) if !snapshot => return Err("NEX_EPOCH_CHANGE"),
            _ => (),
        }
        self.0 = next;
        Ok(true)
    }
}
#[test]
fn nex_market_sequence() {
    let mut yes = Cursor::default();
    let mut no = Cursor::default();
    let cached = Json::parse(r#"{"hash":""}"#).unwrap();
    let msg = |e: &str, n: i64| {
        Json::object()
            .set("epoch", Json::str(e))
            .set("seq", Json::int(n))
            .set("hash", Json::str(""))
    };
    for cur in [&mut yes, &mut no] {
        assert_eq!(cur.accept(&cached, true), Ok(true));
        assert_eq!(cur.accept(&msg("a", 42), false), Ok(true));
        assert_eq!(cur.accept(&msg("a", 42), false), Ok(false));
        assert_eq!(cur.accept(&msg("a", 41), true), Ok(false));
        assert_eq!(cur.accept(&msg("a", 43), false), Ok(true));
        assert_eq!(cur.accept(&msg("a", 45), false), Err("NEX_SEQUENCE_GAP"));
        assert_eq!(cur.accept(&msg("b", 1), false), Err("NEX_EPOCH_CHANGE"));
        assert!(cur.accept(&cached, false).is_err());
        assert_eq!(cur.accept(&msg("b", 1), true), Ok(true));
        assert_eq!(cur.accept(&msg("b", 2), false), Ok(true));
    }
}
