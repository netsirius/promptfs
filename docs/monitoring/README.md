# Monitoring canaries with PromptFS

PromptFS stores no metrics. Your monitoring stack decides whether a canary is
worse; PromptFS only acts on that decision by setting the canary's weight to 0.
The files here are starting points built only on standard components:
OpenTelemetry Collector (contrib), Prometheus, Alertmanager, Grafana and Datadog.

## The flow

```
your app (SDK) ── span attributes promptfs.prompt / .environment / .ref / .commit
      │
      ▼
OTel Collector ── spanmetrics connector ──► Prometheus series per prompt, env, ref
      │
      ▼
Prometheus rule (or Grafana / Datadog monitor) decides: "this canary is worse"
      │  alert labels: promptfs_prompt, promptfs_environment, promptfs_ref,
      │                promptfs_action="rollback"
      ▼
Alertmanager / Grafana / Datadog webhook ──► POST /v1/webhooks/alertmanager
      │                                      (Bearer token scoped to the environment)
      ▼
promptfs commits (or opens a PR) setting that ref's weight to 0 in
.promptfs/deployments.yaml
      │
      ▼
the normal path: Git webhook ──► bundle rebuilt ──► pushed to SDKs over SSE
```

The rollback is an ordinary Git change, so it is reviewed, audited and reverted
like any other. Nothing in PromptFS keeps state about the alert.

The SDKs set the `promptfs.*` attributes on your current span (D-038). Token
counts come from your own model-call instrumentation, using the OpenTelemetry
GenAI conventions (`gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`,
`gen_ai.request.model`). For the per-ref numbers to be right, those attributes
and the `promptfs.*` attributes must be on the **same span**, and only one span
per model call should carry `promptfs.prompt`. Otherwise one call is counted
twice.

## Files

| File | What it is for |
|---|---|
| `otel-collector/spanmetrics.yaml` | Collector config: spans to call counts and duration histograms per prompt, environment and ref. Optionally token sums per ref (`sum` connector). |
| `prometheus/promptfs-rules.yaml` | Recording rules (rate, error ratio, p95 per ref and for the rest of the traffic) and the `PromptfsCanaryErrorRatioHigh` alert. A latency alert that notifies humans only. |
| `prometheus/promptfs-rules.test.yaml` | `promtool test rules` cases: a bad canary fires; a low-volume canary and a bad stable target do not. |
| `alertmanager/alertmanager.yaml` | Route for `promptfs_action="rollback"` to the promptfs webhook, one receiver per environment. |
| `grafana/promptfs-canary-dashboard.json` | Dashboard per prompt and environment: requests, error ratio, p95 latency, tokens per call, each split by ref. |
| `grafana/alerting-provisioning.yaml` | Grafana-managed alternative to Alertmanager: webhook contact point, notification policy and the same alert rule. |
| `datadog/span-metrics.json` | Span-based metrics (`POST /api/v2/apm/config/metrics`, one body per entry) tagged `promptfs_prompt`, `promptfs_environment`, `promptfs_ref`. |
| `datadog/monitor-canary-error-ratio.json` | Metric monitor on those metrics, one alert per ref, that notifies the webhook only when it triggers. |
| `datadog/webhook-promptfs-rollback.json` | Webhooks integration (`POST /api/v1/integration/webhooks/configuration/webhooks`) whose payload has the Alertmanager shape, so the same endpoint works. |
| `datadog/webhook-payload.json` | The same payload, readable, for pasting into the Datadog UI. |

### Metric and label names

The collector produces these Prometheus names (dots become underscores, unit and
type suffixes are added by the exporter's default translation):

| Prometheus | From |
|---|---|
| `traces_span_metrics_calls_total` | spanmetrics `traces.span.metrics.calls` |
| `traces_span_metrics_duration_seconds_bucket` / `_sum` / `_count` | spanmetrics `traces.span.metrics.duration`, unit pinned to `s` |
| `promptfs_tokens_input_total`, `promptfs_tokens_output_total` | optional `sum/promptfs` connector |
| labels `promptfs_prompt`, `promptfs_environment`, `promptfs_ref` | span attributes `promptfs.*` |
| label `status_code`: `STATUS_CODE_UNSET` \| `STATUS_CODE_OK` \| `STATUS_CODE_ERROR` | span status |

If you run Prometheus with UTF-8 names and a translation strategy that keeps
dots, the labels arrive as `promptfs.prompt` and so on. The webhook accepts
both spellings, but the PromQL in these files must then be rewritten.

### Prometheus or Grafana, not both

Use either `alertmanager/` or `grafana/alerting-provisioning.yaml` to deliver
rollback alerts. Both receiving the same alert means two deliveries. The repeat
is harmless (rolling back a ref already at 0 changes nothing), but it is noise.

The Grafana rule reads the recording rules, so load
`prometheus/promptfs-rules.yaml` into your data source either way: Prometheus
itself, or Mimir / Grafana Cloud as data-source-managed rules. If you already
run Prometheus with these rules, its own `PromptfsCanaryErrorRatioHigh` alert
can go through Grafana's Alertmanager instead, and you can skip the `groups:`
section of the provisioning file.

Provisioning `policies:` **replaces Grafana's whole notification policy tree**.
Merge your existing policies into that file first.

## Placeholders you must tune

Nothing below is a recommendation for your traffic: every value is a starting
point to replace.

| What | Where | Placeholder |
|---|---|---|
| promptfs server URL | alertmanager, grafana, datadog | `https://promptfs.example.com` |
| Token per environment | alertmanager `credentials_file`, grafana `$PROMPTFS_PRODUCTION_WEBHOOK_TOKEN`, datadog `custom_headers` | one route and receiver per environment |
| Relative margin | rules, grafana | canary ratio > 2x the rest |
| Absolute margin | rules, grafana | and > rest + 1 percentage point |
| Minimum volume | rules, grafana | 100 calls per 5 min on each side |
| Persistence | rules `for:` | 10 min (error), 15 min (latency) |
| Latency factor | rules | p95 > 1.5x the rest; notify only |
| Datadog threshold | monitor | error ratio > 5 %, at least 300 calls in 15 min |
| Datadog canary scope | monitor | `promptfs_ref:heads/canary*` |
| Histogram buckets | collector | 100 ms to 120 s |
| Trace backend | collector `otlp/traces` | `tempo:4317` |

## Statistics: what can go wrong

**Minimum sample size.** A canary at 5 % weight may see 20 calls in five
minutes. One error is then a 5 % error ratio and means nothing. Every alert here
requires a minimum number of calls on both the canary and the rest before it can
fire. As a rough guide, telling a 2 % error ratio from a 1 % one with reasonable
confidence takes a few thousand calls per side; telling 10 % from 1 % takes around a
hundred (two-proportion test, 5 % significance, 80 % power). Pick the minimum
from the smallest regression you care about, not from how fast you want an
answer.

**Peeking.** The rule is evaluated every 30 seconds. Checking repeatedly and
stopping the first time a test "passes" inflates the false-positive rate far
above what one check suggests. The `for:` clause (the condition must hold for
the whole period) and the margins (both relative and absolute) are what keep
this in check. Shortening `for:` or narrowing the margins makes false rollbacks
more likely, even if each single evaluation looks strict.

**Asymmetry: rollback needs less evidence than promotion.** A false rollback
costs little: traffic returns to the version that was already serving, and
someone raises the weight again. A false promotion ships a regression to every
user. So these rules are deliberately quick to roll back, and none of them
promote.

**Promotion is never triggered by an alert.** An alert answers "is something
wrong now?". Promotion needs "is the canary at least as good, with enough
evidence, on every metric that matters?", which includes quality and
evaluations (`gen_ai.evaluation.*`), cost and latency, and usually a human
judgement. An alert that resolves only means the evidence of a problem went
away. It does not mean the canary has been proven good. That is why the webhook
acts only on `firing`, ignores `resolved`, and accepts no action except
`rollback`. Promote with `promptfs-server promote <prompt> --env <env>
[--weight N]` or by editing `.promptfs/deployments.yaml` in a reviewed PR.

**Only the canary is rolled back.** A canary is compared with the rest of the
traffic, not the overall ratio, which the canary itself would dilute. The rules
also require the ref to carry less traffic than the rest, so a stable target
that gets worse than its canary never produces a rollback alert for itself.

## Without the promptfs server

If you do not run the server, or your monitor cannot send this payload, have
the monitor trigger a CI job (for example a GitHub Actions `workflow_dispatch`
or `repository_dispatch`) that runs:

```bash
promptfs-server rollback support/classifier --env production --ref heads/canary-gpt4o
```

Leaving out `--ref` sets every target except the first (stable) one to 0.

## Datadog notes

- Span attributes are queried as `@promptfs.ref`. The span-based metrics turn
  them into the tags `promptfs_ref`, etc., which the webhook payload reads with
  `$TAGS[promptfs_ref]`.
- Datadog lowercases tag values. Prompt names and refs that contain uppercase
  letters arrive lowercased and will not match. Keep them lowercase.
- `$TAGS[key]` is an empty string when the tag is missing. Send a test
  notification and check that the payload carries all three values before
  relying on it.
- The monitor mentions `@webhook-promptfs-rollback-production` only inside
  `{{#is_alert}}`, so the webhook is called only when it triggers, and the
  payload can hardcode `"status": "firing"`.
- Datadog cannot easily compare one group with the rest of the traffic in a
  single monitor, so this monitor uses an absolute threshold. It is scoped to
  refs named `heads/canary*` so the stable target is never a candidate. Adapt
  the scope to your naming.
- Validate the monitor before creating it, with `POST /api/v1/monitor/validate`
  or by pasting the query into the monitor editor.
