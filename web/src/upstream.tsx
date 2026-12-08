import { z } from "zod";

const verdict = z.enum(["pass", "fail"]);
const tally = { passed: z.number().int().nonnegative(), failed: z.number().int().nonnegative(),
  warnings: z.number().int().nonnegative(), skipped: z.number().int().nonnegative(), info: z.number().int().nonnegative() };
export const upstreamConformance = z.object({
  source: z.literal("modelcontextprotocol/conformance"), verdict,
  scenarios_total: z.number().int().nonnegative(), scenarios_passed: z.number().int().nonnegative(),
  scenarios_failed: z.number().int().nonnegative(), checks_total: z.number().int().nonnegative(),
  ...tally, wire_schema_failures: z.number().int().nonnegative(),
  scenarios: z.array(z.object({ name: z.string(), verdict, ...tally, failed_check_ids: z.array(z.string()) })),
});
export type UpstreamConformance = z.infer<typeof upstreamConformance>;

export function UpstreamPanel({ data }: { data: UpstreamConformance }) {
  const failing = data.scenarios.filter(s => s.verdict === "fail");
  const counts: [string, string][] = [
    ["Scenarios", `${data.scenarios_passed}/${data.scenarios_total}`], ["Checks", `${data.checks_total}`],
    ["Passed", `${data.passed}`], ["Failed", `${data.failed}`], ["Warnings", `${data.warnings}`],
    ["Wire-schema failures", `${data.wire_schema_failures}`],
  ];
  return <section className="panel check-result upstream" aria-label="Upstream MCP conformance">
    <h2>Upstream MCP Conformance <span className={`badge ${data.verdict}`} role="status"
      aria-label="Upstream verdict">{data.verdict}</span></h2>
    <p>Imported from {data.source}. Only scenario names, check IDs and statuses are kept.</p>
    <dl>{counts.map(([label, value]) => <div key={label}><dt>{label}</dt><dd>{value}</dd></div>)}</dl>
    {failing.length > 0 && <ul aria-label="Failing upstream scenarios">{failing.map(s => <li key={s.name}>
      <strong>{s.name}</strong>: {s.failed_check_ids.join(", ")}</li>)}</ul>}
  </section>;
}
