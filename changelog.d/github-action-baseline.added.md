The GitHub Action accepts a `baseline` summary or report directory for workload
runs with the `v0.7.0+` CLI. The job summary shows aggregate metric changes
and regression verdicts without exposing run names or targets. Leaving
`baseline` empty keeps the default `0.6.0` invocation unchanged.
