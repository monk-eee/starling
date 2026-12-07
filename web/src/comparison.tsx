import { z } from "zod";

const value = z.number().nullable();
const delta = z.object({ baseline: value, current: value, delta: value, change_pct: z.number().optional() });
const side = z.object({ name: z.string(), requests: z.number().int().nonnegative() });
export const comparison = z.object({
  baseline: side, current: side,
  p50_ms: delta, p95_ms: delta, p99_ms: delta, throughput_rps: delta,
  error_rate_pct: delta, tool_error_rate_pct: delta, initialize_success_rate_pct: delta,
  protocol_violations: z.object({ baseline: z.number(), current: z.number(), delta: z.number() }),
  regression: z.object({
    status: z.enum(["passed", "failed", "incomplete"]),
    checks: z.array(z.object({
      metric: z.string(), expected: z.string(), observed: value, observed_unit: z.string(), passed: z.boolean().nullable(),
    })),
  }).optional(),
});
export type Comparison = z.infer<typeof comparison>;

const show = (n: number | null, unit: string) =>
  n === null ? "\u2014" : `${n.toLocaleString("en", { maximumFractionDigits: 2 })}${unit}`;
const signed = (n: number | null, unit: string) => `${n !== null && n > 0 ? "+" : ""}${show(n, unit)}`;

export function BaselineComparison({ data }: { data: Comparison }) {
  const r = data.regression;
  const v = data.protocol_violations;
  const rows: [string, z.infer<typeof delta>, string, string][] = [
    ["p50", data.p50_ms, " ms", " ms"], ["p95", data.p95_ms, " ms", " ms"], ["p99", data.p99_ms, " ms", " ms"],
    ["Throughput", data.throughput_rps, " req/s", " req/s"], ["Error rate", data.error_rate_pct, "%", " pp"],
    ["Tool error rate", data.tool_error_rate_pct, "%", " pp"],
    ["Initialize success", data.initialize_success_rate_pct, "%", " pp"],
  ];
  return <section className="panel check-result comparison" aria-label="Baseline comparison">
    <h2>Baseline comparison {r && <span className={`badge ${r.status}`} role="status"
      aria-label="Regression verdict">Regression {r.status}</span>}</h2>
    <p>Baseline {data.baseline.name} ({data.baseline.requests} requests) against this run
      ({data.current.requests} requests). Positive latency and negative throughput changes are slower.</p>
    <div className="table-wrap"><table>
      <thead><tr><th>Metric</th><th>Baseline</th><th>Current</th><th>Change</th></tr></thead>
      <tbody>{rows.map(([label, d, unit, deltaUnit]) => <tr key={label}>
        <th scope="row">{label}</th><td>{show(d.baseline, unit)}</td><td>{show(d.current, unit)}</td>
        <td>{signed(d.delta, deltaUnit)}{d.change_pct !== undefined && ` (${signed(d.change_pct, "%")})`}</td>
      </tr>)}
      <tr><th scope="row">Protocol violations</th><td>{v.baseline}</td><td>{v.current}</td><td>{signed(v.delta, "")}</td></tr>
      </tbody>
    </table></div>
    {r && <div className="table-wrap"><table>
      <thead><tr><th>Regression check</th><th>Required</th><th>Observed</th><th>Result</th></tr></thead>
      <tbody>{r.checks.map(c => <tr key={c.metric}>
        <th scope="row">{c.metric}</th><td>{c.expected}</td><td>{signed(c.observed, c.observed_unit)}</td>
        <td className={c.passed === false ? "case-failed" : "case-passed"}>
          {c.passed === null ? "Not evaluated" : c.passed ? "Pass" : "Fail"}</td>
      </tr>)}</tbody>
    </table></div>}
  </section>;
}
