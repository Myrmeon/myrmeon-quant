import type { OperatorStatus } from "../../api";

export type RetirementRow = { id: string; row?: OperatorStatus; verified: boolean };

// Each result belongs to its own observation, never to an atomic portfolio cut.
// The operator bridge serializes access. A failed receipt must remain in the count.
export async function inspectRetirements(
  ids: readonly string[],
  read: (request: { id: string; operation: "STATUS" }) => Promise<OperatorStatus>,
): Promise<RetirementRow[]> {
  const rows: RetirementRow[] = [];
  if (ids.length < 2 || ids.length > 16 || new Set(ids).size !== ids.length) {
    return ids.map(id => ({ id, verified: false }));
  }
  for (const id of ids) {
    try {
      const row = await read({ id, operation: "STATUS" });
      if (row.id !== id || !row.contract || !row.account || !row.strategy ||
          !/^\d{1,19}$/.test(row.observed_at_ns) || Number(row.observed_at_ns) <= 0) {
        rows.push({ id, verified: false });
        continue;
      }
      rows.push({ id, row, verified: isVerified(row) });
    } catch {
      rows.push({ id, verified: false });
    }
  }
  // Different submission markers for the same service cannot stand in for two legs.
  for (const item of rows) {
    if (item.row && rows.some(other => other !== item && other.row?.contract === item.row?.contract)) {
      item.verified = false;
    }
  }
  return rows;
}

function isVerified(row: OperatorStatus) {
  return row.retirement_verified === true && row.account_matched === true &&
    row.restored === true && row.stopped === true && row.stop_durable === true &&
    row.draining === true && row.reduction_durable === true && row.journal_blocked === false &&
    row.economic_sequence === row.durable_prefix && /^[1-9]\d*$/.test(row.durable_prefix) &&
    row.position_count === 0 && row.unknown_count === 0 && row.unsettled === false &&
    row.orders_state === "CLEAR" && row.economic_state === "CLEAR";
}

type Call = (request: Record<string, string>) => Promise<OperatorStatus>;
export type GroupPhase = "CHECK" | "REDUCE" | "DURABLE" | "EXIT";
export type GroupResult = { failed?: { phase: GroupPhase; id: string }; requested: string[] };

function eligible(r: OperatorStatus) {
  return r.group_exit_ready === true && r.exit_supported === true && r.account_matched === true &&
    r.restored === true && r.stopped === false && r.journal_blocked === false &&
    r.unknown_count === 0 && r.unsettled === false && r.draining === false &&
    typeof r.reducing === "boolean" && typeof r.handoff_protection === "boolean";
}

// A service already in durable wind-down needs no second command. An unrelated
// STOP, missing proof or a duplicate receipt must never count as another leg.
function priorExit({ row, verified }: RetirementRow) {
  return verified || (row?.draining === true && row.reducing === true && row.reduction_durable === true &&
    row.stopped === false && row.restored === true && row.journal_blocked === false);
}

export function groupBlocker(rows: RetirementRow[]): string | undefined {
  if (rows.length < 2 || rows.length > 16) return "SIZE";
  const seen = new Set<string>();
  const contracts = new Set<string>();
  let remaining = 0;
  for (const item of rows) {
    const r = item.row;
    if (!r || !r.id || r.id !== item.id || !r.contract || !r.account || !r.strategy ||
        !r.instrument || !r.product || !r.venue || !r.outcome || !r.expires_at ||
        !/^[0-9a-f]{64}$/.test(r.revision) || seen.has(r.id) || contracts.has(r.contract)) return item.id;
    seen.add(r.id);
    contracts.add(r.contract);
    if (priorExit(item)) continue;
    if (!eligible(r)) return item.id;
    remaining++;
  }
  return remaining ? undefined : "DONE";
}

function sameBinding(a: OperatorStatus, b: OperatorStatus) {
  return a.id === b.id && a.contract === b.contract && a.strategy === b.strategy &&
    a.account === b.account && a.venue === b.venue && a.instrument === b.instrument &&
    a.product === b.product && a.outcome === b.outcome && a.expires_at === b.expires_at &&
    a.handoff_protection === b.handoff_protection;
}

// Created only from an explicit preview. No stored group authority or retry queue.
export function reviewRetirements(rows: RetirementRow[]) {
  if (groupBlocker(rows) !== undefined) return;
  const plan = rows.map(item => ({ prior: priorExit(item), row: { ...item.row! } }));
  const expires = performance.now() + 120_000;
  let used = false;
  return async (call: Call, progress: (phase: GroupPhase, id: string) => void,
                signal: AbortSignal): Promise<GroupResult> => {
    const requested: string[] = [];
    let phase: GroupPhase = "CHECK";
    let id = "";
    if (used) return { failed: { phase, id }, requested };
    used = true;
    const check = (next: GroupPhase, target: string) => {
      phase = next;
      id = target;
      if (signal.aborted || performance.now() >= expires) throw new Error("Review expired");
      progress(next, target);
    };
    try {
      // Refresh the entire set before touching any one service. Revisions bind
      // the restore epoch, authorization generation and restriction sequence.
      for (const item of plan) {
        check("CHECK", item.row.id);
        const fresh = await readOne(item.row, call);
        if (item.prior ? !priorExit(fresh) :
            (!eligible(fresh.row) || fresh.row.reducing !== item.row.reducing)) throw new Error("Changed");
      }
      const pending = plan.filter(item => !item.prior);
      for (const item of pending) {
        if (item.row.reducing) continue;
        check("REDUCE", item.row.id);
        const r = await call({ id, operation: "REDUCE_ONLY", revision: item.row.revision });
        if (!sameBinding(item.row, r) || !r.reducing || r.draining || r.stopped ||
            !/^[0-9a-f]{64}$/.test(r.revision) || r.revision === item.row.revision) throw new Error("Unconfirmed");
        item.row = { ...r };
      }
      // Only STATUS is polled. An ambiguous mutation never gets retried.
      for (const item of pending) {
        const until = performance.now() + 6000;
        for (;;) {
          check("DURABLE", item.row.id);
          const { row: r } = await readOne(item.row, call);
          if (!r.reducing || r.draining || r.stopped || r.journal_blocked ||
              !r.restored || r.unknown_count !== 0 || r.unsettled !== false) throw new Error("Blocked");
          if (eligible(r) && r.reduction_durable === true) break;
          if (performance.now() >= until) throw new Error("Pending");
          await new Promise(resolve => setTimeout(resolve, 150));
        }
      }
      for (const item of pending) {
        check("EXIT", item.row.id);
        const r = await call({ id, operation: "CLOSE_AND_STOP", revision: item.row.revision,
          group_guard: "durable_reduction" });
        if (!sameBinding(item.row, r) || !r.draining || !r.reducing) throw new Error("Unconfirmed");
        requested.push(id);
      }
      return { requested };
    } catch {
      return { requested, failed: { phase, id } };
    }
  };
}

async function readOne(expected: OperatorStatus, call: Call) {
  const r = await call({ id: expected.id, operation: "STATUS" });
  if (!sameBinding(expected, r) || expected.revision !== r.revision) throw new Error("Changed");
  return { id: r.id, row: r, verified: isVerified(r) };
}
