use super::*;
use crate::polymarket::clob::tests::{peer, respond};
use std::{
    io::Read,
    net::TcpListener,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

// Independent eth-account 0.13 EIP-1559 fixture for a synthetic key and exact router ABI.
const RAW: &str = concat!(
    "02f8d38189078506fc23ac0085174876e800830186a09412121212006e4cd160d18e3f00711da5c337260080b864d217a3cc",
    "0100000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000",
    "00000000000000000000000000000000000000000000000000000000003d0900",
    "c080a01e78b4c5a71b5bc4d572c9fd19766385c33733b60dbfd5b0383a78618af458aa",
    "a079569549957fc57c67a20463c29747369b8d0054a98d418a04ba478552571193"
);
const HASH: &str = "0x69cfdb3b66c0a904d279522ded5b19b58c50fc8382c733b2060725a35f6726b6";

fn outcomes() -> Vec<OutcomeAsset> {
    let mut id = [0; 32];
    id[0] = 1;
    let condition = B256::from(id);
    let yes = U256::from_be_bytes(id).to_string();
    id[31] = 1;
    let no = U256::from_be_bytes(id).to_string();
    super::super::market_outcomes(
        &Json::object()
            .set("id", Json::str("42"))
            .set("conditionId", hex_value(condition))
            .set("version", Json::str("v2"))
            .set(
                "outcomes",
                Json::array(vec![Json::str("No"), Json::str("Yes")]),
            )
            .set(
                "positionIds",
                Json::array(vec![Json::str(yes), Json::str(no)]),
            ),
    )
    .unwrap()
}

fn request(stream: &mut impl Read) -> Option<Json> {
    let mut head = vec![];
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            Ok(0) | Err(_) if head.is_empty() => return None,
            result => panic!("unexpected disconnection: {result:?}"),
        }
    }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("POST / HTTP/1.1\r\n"));
    let len = head
        .lines()
        .find_map(|row| {
            let (name, val) = row.split_once(':')?;
            name.eq_ignore_ascii_case("Content-Length")
                .then(|| val.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).unwrap();
    Some(Json::parse(std::str::from_utf8(&bytes).unwrap()).unwrap())
}

fn word(value: u64) -> Json {
    Json::str(format!("0x{value:064x}"))
}

#[derive(Default)]
struct Chain {
    broadcasts: AtomicUsize,
    empty_sockets: AtomicUsize,
    receipt_visible: AtomicBool,
    wrong_chain: AtomicBool,
}

#[test]
fn controlled_polygon_submission_is_fenced_and_recovers_exact_bytes_once() {
    let key = SigningKey::from_slice(&[0x11; 32]).unwrap();
    let wallet = Wallet::eoa(eoa_address(&key));
    let market = outcomes();
    let gas = GasPolicy {
        gas_limit: 100_000,
        max_fee_per_gas_wei: 100_000_000_000,
        priority_fee_per_gas_wei: 30_000_000_000,
        max_total_fee_wei: 10_000_000_000_000_000,
    };
    let intent = Digest::of(b"exact approved redemption");
    let approval = Approval {
        intent,
        wallet: wallet.funder,
        outcomes: &market,
        asset: &market[0],
        amount_1e6: 4_000_000,
        gas,
    };
    let path = std::env::temp_dir().join(format!(
        "myrmeon-redemption-wire-{}-{}",
        std::process::id(),
        jsonutil::now_ns()
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let ca = include_bytes!("../../tests/binance_fixture/ca.der").to_vec();
    let sender = || {
        Sender::controlled(
            addr,
            ca.clone(),
            Duration::from_secs(3),
            &path,
            wallet,
            key.clone(),
        )
        .unwrap()
    };
    let first_session = sender();
    let store = first_session.state.join("prepared.json");

    let chain = Arc::new(Chain::default());
    let (stop, closed) = std::sync::mpsc::channel();
    let peer = thread::spawn({
        let chain = chain.clone();
        let store = store.clone();
        move || loop {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if closed.recv_timeout(Duration::from_millis(2))
                        != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                    continue;
                }
                Err(error) => panic!("local Polygon peer: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            let mut tls = peer(stream);
            let Some(req) = request(&mut tls) else {
                chain.empty_sockets.fetch_add(1, Ordering::SeqCst);
                continue;
            };
            let args = req.get("params").unwrap().as_array().unwrap();
            let method = req.str_field("method").unwrap();
            let result = match method {
                "eth_chainId" => Json::str(if chain.wrong_chain.load(Ordering::SeqCst) {
                    "0x1"
                } else {
                    "0x89"
                }),
                "eth_getBlockByNumber" => {
                    assert_eq!(args, &[Json::str("finalized"), Json::Bool(false)]);
                    Json::object().set("hash", hex_value(B256::repeat_byte(0xad)))
                }
                "eth_call" => {
                    assert_eq!(
                        args[1].get("blockHash"),
                        Some(&hex_value(B256::repeat_byte(0xad)))
                    );
                    assert_eq!(args[1].get("requireCanonical"), Some(&Json::Bool(true)));
                    let data = args[0].str_field("data").unwrap();
                    let abi =
                        |function: &str| format!("0x{}", hex::encode(&keccak256(function)[..4]));
                    let selector = &data[..10];
                    if selector == abi("moduleById(uint256)")
                        || selector == abi("hasResult(bytes31)")
                    {
                        word(1)
                    } else if selector == abi("getPayout(uint256,uint256)") {
                        // The selected outcome loses. Zero payout still burns and settles cost basis.
                        word(if &data[72..74] == "00" { 0 } else { 1_000_000 })
                    } else {
                        assert_eq!(selector, abi("balanceOf(address,uint256)"));
                        word(4_000_000)
                    }
                }
                "eth_getCode" => {
                    assert_eq!(args, &[hex_value(wallet.funder), Json::str("pending")]);
                    Json::str("0x")
                }
                "eth_getTransactionCount" => {
                    assert_eq!(args[0], hex_value(wallet.funder));
                    assert!(matches!(args[1].as_str(), Some("pending" | "finalized")));
                    Json::str("0x7")
                }
                "eth_estimateGas" => {
                    assert_eq!(args[0].str_field("value"), Ok("0x0"));
                    assert_eq!(args[0].get("from"), Some(&hex_value(wallet.funder)));
                    Json::str("0xea60")
                }
                "eth_getBalance" => Json::str("0x1000000000000000"),
                "eth_sendRawTransaction" => {
                    let row = jsonutil::load(&store).unwrap();
                    let saved = row.get(&intent.hex()).unwrap();
                    assert_eq!(saved.str_field("status"), Ok("PREPARED"));
                    assert_eq!(saved.str_field("tx_hash"), Ok(HASH));
                    assert_eq!(args, &[Json::str(format!("0x{RAW}"))]);
                    assert_eq!(chain.broadcasts.fetch_add(1, Ordering::SeqCst), 0);
                    continue; // Lose the response after the synthetic chain takes the bytes.
                }
                "eth_getTransactionReceipt" => {
                    assert_eq!(args, &[Json::str(HASH)]);
                    if chain.receipt_visible.load(Ordering::SeqCst) {
                        Json::object()
                            .set("transactionHash", Json::str(HASH))
                            .set("status", Json::str("0x1"))
                    } else {
                        Json::Null
                    }
                }
                _ => panic!("unexpected RPC method {method}"),
            };
            let response = Json::object()
                .set("id", Json::int(1))
                .set("jsonrpc", Json::str("2.0"))
                .set("result", result);
            respond(&mut tls, "200 OK", &response.canonical_string());
        }
    });

    assert_eq!(
        first_session.recover(&approval),
        Ok(Recovery::NoPreparedIdentity)
    );
    let mut passed = |op: &mut dyn FnMut() -> io::Result<usize>| op();
    chain.wrong_chain.store(true, Ordering::SeqCst);
    assert!(first_session.broadcast(&approval, &mut passed).is_err());
    chain.wrong_chain.store(false, Ordering::SeqCst);
    let mut denied =
        |_: &mut dyn FnMut() -> io::Result<usize>| Err(io::ErrorKind::PermissionDenied.into());
    assert_eq!(first_session.broadcast(&approval, &mut denied), Err(super::BroadcastError::ProvenUnsent));
    assert_eq!(
        first_session.recover(&approval),
        Ok(Recovery::NoPreparedIdentity)
    );

    let sent = Identity {
        hash: HASH.parse().unwrap(),
        nonce: 7,
    };
    assert_eq!(
        first_session.broadcast(&approval, &mut passed),
        Ok(Delivery::Ambiguous(sent))
    );
    drop(first_session);
    let restarted = sender();
    assert_eq!(restarted.recover(&approval), Ok(Recovery::Unobserved(sent)));
    assert_eq!(
        restarted.broadcast(&approval, &mut passed),
        Ok(Delivery::PreviouslyPrepared(sent))
    );
    let different_amount = Approval {
        amount_1e6: 1,
        ..approval
    };
    assert!(restarted.recover(&different_amount).is_err());
    let other = Approval {
        intent: Digest::of(b"other intent"),
        ..approval
    };
    assert!(restarted.broadcast(&other, &mut passed).is_err());
    chain.receipt_visible.store(true, Ordering::SeqCst);
    assert!(
        matches!(restarted.recover(&approval), Ok(Recovery::Receipt { identity, .. }) if identity == sent)
    );
    assert_eq!(chain.broadcasts.load(Ordering::SeqCst), 1);
    assert_eq!(chain.empty_sockets.load(Ordering::SeqCst), 1);
    stop.send(()).unwrap();
    peer.join().unwrap();
    fs::remove_file(store).unwrap();
    fs::remove_file(restarted.state.join("writer.lock")).unwrap();
    fs::remove_dir(&restarted.state).unwrap();
    fs::remove_dir(path).unwrap();
}

#[test]
fn gas_and_funding_wallet_require_explicit_bounds() {
    let gas = GasPolicy {
        gas_limit: 10,
        max_fee_per_gas_wei: 100,
        priority_fee_per_gas_wei: 50,
        max_total_fee_wei: 999,
    };
    assert!(gas.worst_case().is_err());
    assert!(GasPolicy {
        max_fee_per_gas_wei: u128::MAX,
        ..gas
    }
    .worst_case()
    .is_err());
    assert!(GasPolicy {
        priority_fee_per_gas_wei: 101,
        max_total_fee_wei: 1000,
        ..gas
    }
    .worst_case()
    .is_err());
    let key = SigningKey::from_slice(&[0x11; 32]).unwrap();
    let wallet = Wallet {
        signer: eoa_address(&key),
        funder: Address::repeat_byte(0x05),
        kind: Kind::Safe,
    };
    let ca = include_bytes!("../../tests/binance_fixture/ca.der").to_vec();
    assert!(Sender::controlled(
        "127.0.0.1:1".parse().unwrap(),
        ca,
        Duration::from_secs(3),
        &std::env::temp_dir(),
        wallet,
        key
    )
    .is_err());
}
