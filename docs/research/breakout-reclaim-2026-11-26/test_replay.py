import csv, io, unittest
from datetime import datetime, timezone, timedelta
import replay

BASE = datetime(2026,11,25,15,tzinfo=timezone.utc)
def t(s): return (BASE + timedelta(seconds=s)).isoformat()
def run(values, start=900, end=1000, fee=0, slip=0):
    inp = io.StringIO()
    writer = csv.writer(inp)
    writer.writerow(["symbol","timestamp","bid","ask"])
    for s,m in values: writer.writerow(["TEST",t(s),m-0.05,m+0.05])
    inp.seek(0)
    return replay.run(inp,replay.timestamp(t(start)),replay.timestamp(t(end)),slip,fee)

class ReplayTests(unittest.TestCase):
    def test_entries_and_costs(self):
        history=[(s,100) for s in range(0,900,5)]
        history += [(900,99.50),(901,99.4),(902,99.3),(902,99.29),(903,99.2)]
        history += [(904,100.5),(905,100.6),(906,100.7),(907,100.8)]
        history += [(s,100.8) for s in range(908,1220,5)]
        ledger, stats = run(history,slip=1,fee=0.5)
        self.assertEqual([(r["pattern"],r["side"]) for r in ledger if r["edge"]=="low"],
                         [("continuation","sell"),("reclaim","buy")])
        cont, reclaim=[r for r in ledger if r["edge"]=="low"]
        self.assertEqual(cont["entry_utc"],replay.iso(replay.timestamp(t(903))))
        self.assertEqual(reclaim["entry_utc"],replay.iso(replay.timestamp(t(907))))
        self.assertAlmostEqual(float(cont["entry_price"]),99.15)
        self.assertAlmostEqual(float(reclaim["entry_price"]),100.85)
        self.assertAlmostEqual(float(reclaim["exit_price"]),100.75)
        self.assertAlmostEqual(reclaim["net_bps"],reclaim["spread_inclusive_bps"]-3)
        self.assertEqual(reclaim["status"],"completed")
        self.assertEqual(stats["TEST"]["same_time_changed_quotes"],1)

    def test_insufficient_warmup(self):
        xs=[(s,100) for s in range(2,900,5)]+[(900,99.5),(902,99.4),(903,99.3)]
        ledger, stats=run(xs)
        self.assertEqual(ledger,[])
        self.assertEqual(stats["TEST"]["quotes_with_valid_lookback"],0)

    def test_exact_tick_at_buffer_does_not_confirm(self):
        stream = io.StringIO()
        w = csv.writer(stream)
        w.writerow(["symbol", "timestamp", "bid", "ask"])
        for s in range(0, 900, 5):
            w.writerow(["JPY", t(s), "158.200", "158.202"])
        for s, b, a in [(900, "158.193", "158.200"), (901, "158.187", "158.194"),
                        (903, "158.187", "158.194"), (904, "158.187", "158.194")]:
            w.writerow(["JPY", t(s), b, a])
        stream.seek(0)
        rows, counts = replay.run(stream, replay.timestamp(t(900)), replay.timestamp(t(1000)), 0, 0)
        self.assertEqual(counts["JPY"]["breaches_low"], 1)
        self.assertEqual(rows, [])

    def test_quote_gap_and_window_censor(self):
        base=[(s,100) for s in range(0,900,5)]+[(900,99.50),(902,99.1)]
        ledger, stats=run(base+[(930,99)])
        self.assertEqual(ledger[0]["status"],"censored_entry_gap")
        ledger, stats=run(base+[(903,99)],end=903)
        self.assertEqual(ledger[0]["status"],"censored_entry_window")
        ledger, stats=run(base)
        self.assertEqual(ledger[0]["status"],"censored_entry_end_of_data")
        ledger, stats=run(base+[(903,99)])
        self.assertEqual(ledger[0]["status"],"censored_exit_end_of_data")
        ledger, stats=run(base+[(903,99),(1250,99)])
        self.assertEqual(ledger[0]["status"],"censored_exit_gap")

    def test_sign_and_causal_hold(self):
        base=[(s,100) for s in range(0,900,5)]
        xs=base+[(900,101),(901,100.05),(902,101),(903,101),(904,101),(905,101),
                 (906,99),(907,99),(908,99),(909,99)]
        rows, _=run(xs)
        up=[r for r in rows if r["edge"]=="high"]
        self.assertEqual(up[0]["signal_utc"],replay.iso(replay.timestamp(t(904))))
        self.assertEqual([r["side"] for r in up],["buy","sell"])
        self.assertEqual(up[1]["signal_utc"],replay.iso(replay.timestamp(t(908))))

if __name__=="__main__": unittest.main()
