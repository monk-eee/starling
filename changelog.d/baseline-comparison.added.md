`starling run --baseline <PATH>` compares a run with a saved report directory or
`summary.json` and writes `comparison.json` with baseline, current and delta for
latency percentiles, throughput, error rates, protocol violations and handshake
success. Optional `baseline:` regression rules gate the exit status and JUnit
report, the offline HTML report shows a baseline comparison panel, and
`starling compare` diffs two saved reports without sending requests.
