"""Produce independent offline EIP-712 and exact HTTP-body HMAC vectors for two position systems."""
import argparse
import base64
import hashlib
import hmac
import json
from pathlib import Path

from eth_account import Account
from eth_account.messages import encode_typed_data

FIELDS = [("salt","uint256"),("maker","address"),("signer","address"),("tokenId","uint256"),
          ("makerAmount","uint256"),("takerAmount","uint256"),("side","uint8"),("signatureType","uint8"),
          ("timestamp","uint256"),("metadata","bytes32"),("builder","bytes32")]
DOMAIN = [("name","string"),("version","string"),("chainId","uint256"),("verifyingContract","address")]
ROUTES = [("v1",False,"17","2","0xE111180000d2663C0091e4f400237545B87B996B"),
          ("v1",True, "17","2","0xe2222d279d744050d28e00520010520000310F59"),
          ("v2",False,"512","3","0xe3333700cA9d93003F00f0F71f8515005F6c00Aa")]
OWNER = "00000000-0000-0000-0000-000000000000"

def entries(pairs):
    return [{"name":key,"type":kind} for key,kind in pairs]

def main(out):
    # Published synthetic vector material, local signing/verifying only.
    acct=Account.from_key(hashlib.sha256(b"Myrmeon public Polymarket EOA vector 2026").digest())
    cases=[]
    for version,neg,asset,dom,contract in ROUTES:
        for side in (0,1):
            maker,taker = (5_000_000,10_000_000) if not side else (10_000_000,5_000_000)
            order={"salt":134217731,"maker":acct.address,"signer":acct.address,"tokenId":int(asset),
                   "makerAmount":maker,"takerAmount":taker,"side":side,"signatureType":0,"timestamp":1700000000123,
                   "metadata":"0x"+"00"*32,"builder":"0x"+"00"*32}
            domain={"name":"Polymarket CTF Exchange","version":dom,"chainId":137,"verifyingContract":contract}
            def encode(d):
                return encode_typed_data(full_message={"types":{"EIP712Domain":entries(DOMAIN),"Order":entries(FIELDS)},
                                        "domain":d,"primaryType":"Order","message":order})
            msg=encode(domain); sig=acct.sign_message(msg)
            assert Account.recover_message(msg,signature=sig.signature)==acct.address
            other={**domain,"version":"2" if dom=="3" else "3"}
            assert Account.recover_message(encode(other),signature=sig.signature)!=acct.address
            hexsig="0x"+sig.signature.hex()
            wire={**order,**{k:str(order[k]) for k in ("tokenId","makerAmount","takerAmount","timestamp")},
                  "side":"SELL" if side else "BUY","signature":hexsig,"expiration":"0"}
            body=json.dumps({"order":wire,"owner":OWNER,"orderType":"FAK","deferExec":False,"postOnly":False},sort_keys=True,separators=(",",":"))
            mac=hmac.digest(b"public-fixture-only",("1700000000POST/order"+body).encode(),"sha256")
            cases.append({"version":version,"negative_risk":neg,"side":wire["side"],"asset":asset,
                          "domain":domain,"maker":acct.address,"body":body,"order_hash":"0x"+sig.message_hash.hex(),
                          "l2":base64.urlsafe_b64encode(mac).decode(),"wrong_domain_recovery_rejected":True})
    out.parent.mkdir(parents=True,exist_ok=True)
    out.write_text(json.dumps({"schema":"myrmeon-polymarket-signature-vectors/1","examples":cases},indent=2)+"\n")
    print(len(cases),"offline EIP-712 vectors")

if __name__=="__main__":
    p=argparse.ArgumentParser();p.add_argument("output",type=Path);main(p.parse_args().output)
