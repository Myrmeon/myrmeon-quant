"""Public market lookup using isolated HTTP responses, no accounts or remote I/O."""
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0,str(Path(__file__).resolve().parents[2]/"mcp"))
import operator_live
import myrmeon_mcp_polymarket as feed


class PublicTicket(unittest.TestCase):
    def setUp(self):
        self.market=dict(id="17",closed=False,active=True,acceptingOrders=True,
                         conditionId="0x"+"a"*64,clobTokenIds='["51","52"]',
                         feesEnabled=True,feeSchedule=dict(rate="0.01001",exponent=1))
        self.book=dict(market=self.market["conditionId"],asset_id="51",tick_size="0.01",
                       asks=[dict(size="0",price="0.1"),dict(size="10",price="0.7"),dict(size="1",price="0.6")],
                       bids=[dict(size="10",price="0.41"),dict(size="2",price="0.49")])
        self.reader=patch.object(feed,"read_public",side_effect=self.read)
        self.reader.start()
        self.addCleanup(self.reader.stop)

    def read(self,host,path,params):
        if host==feed.GAMMA:
            self.assertEqual((path,params),("/markets/17",{}))
            return self.market,{}
        self.assertEqual((host,path,params),(feed.CLOB,"/book",dict(token_id="51")))
        return self.book,{}

    def fetch(self,token="51",mid="17"):
        result=operator_live.handle(None,"manage",dict(operation="PUBLIC_TICKET_MARKET",market_id=mid,asset_id=token))
        return json.loads(json.dumps(result))

    def test_snapshot_and_fee(self):
        self.assertEqual(set(self.fetch("")),{"market"})
        data=self.fetch()
        self.assertEqual([data[k] for k in ("bids","asks","tick_size","fee_bps")],["0.49","0.6","0.01","101"])
        del self.market["feeSchedule"]
        self.assertNotIn("fee_bps",self.fetch())
        self.market["feesEnabled"]=False
        self.assertEqual(self.fetch()["fee_bps"],"0")

    def test_fail_closed(self):
        for token,mid in [("53","17"),("51","../17"),("51","")]:
            with self.assertRaises(ValueError): self.fetch(token,mid)
        for row,changes in [(self.market,dict(closed=True)),(self.market,dict(id="16")),
                            (self.book,dict(asset_id="52")),(self.book,dict(market="other")),
                            (self.book,dict(tick_size="0"))]:
            with patch.dict(row,changes), self.assertRaises(ValueError): self.fetch()


if __name__=="__main__":
    unittest.main()
