import json
import warnings

import pytest
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

import promptfs
from promptfs import Client

SECRET = "CARD-4111-1111-1111"

STABLE = """---
name: classifier
model: gpt-4o-mini
temperature: 0.1
config:
  max_tokens: 64
inputs: [user_input]
---
{{ role("system") }}Classify.{{ role("user") }}{{ user_input }}"""

CANARY = """---
name: classifier
inputs: [user_input]
---
CANARY {{ user_input }}"""


def bundle(time=1_796_515_200, commit="c0ffee"):
    """Weights deliberately not 50/50, so a swapped slice is visible."""
    return json.dumps(
        {
            "format": 1,
            "env": "production",
            "version": f"fnv1a64:{time:016x}",
            "from_commit": commit,
            "from_commit_time": time,
            "prompts": {
                "support/classifier": {
                    "strategy": "weighted",
                    "targets": [
                        {"ref": "tags/v1.2.0", "weight": 9, "commit": "aaa", "blob": "b1", "source": STABLE},
                        {"ref": "heads/exp", "weight": 1, "commit": "bbb", "blob": "b2", "source": CANARY},
                    ],
                },
                "support/broken": {
                    "error": {"file": "prompts/support/broken.prompt.md", "line": 5, "message": "boom"}
                },
            },
        }
    ).encode()


@pytest.fixture
def client():
    return Client(bundle=bundle())


@pytest.fixture(scope="module")
def spans():
    exporter = InMemorySpanExporter()
    provider = TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    trace.set_tracer_provider(provider)
    return exporter


def test_render_returns_the_body_and_the_attribution(client):
    p = client.render("support/classifier", routing_key="k-1", user_input="Where is my order?")
    assert p.resolved_ref in {"tags/v1.2.0", "heads/exp"}
    assert p.commit == {"tags/v1.2.0": "aaa", "heads/exp": "bbb"}[p.resolved_ref]
    assert p.bundle_version == client.bundle_version
    assert "Where is my order?" in p.body
    assert p.messages is None


def test_the_same_key_always_gets_the_same_version(client):
    first = client.render("support/classifier", routing_key="trace-42", user_input="x")
    for _ in range(20):
        again = client.render("support/classifier", routing_key="trace-42", user_input="x")
        assert again.resolved_ref == first.resolved_ref


def test_both_versions_are_reachable_by_weight(client):
    refs = [
        client.render("support/classifier", routing_key=f"k-{i}", user_input="x").resolved_ref
        for i in range(400)
    ]
    canary = refs.count("heads/exp")
    assert 10 < canary < 90, canary


def test_render_messages_splits_on_roles_and_carries_the_frontmatter(client):
    key = next(
        f"k-{i}"
        for i in range(100)
        if client.render("support/classifier", routing_key=f"k-{i}", user_input="x").resolved_ref
        == "tags/v1.2.0"
    )
    p = client.render_messages("support/classifier", routing_key=key, user_input="Hi")
    assert [(m.role, m.content) for m in p.messages] == [("system", "Classify."), ("user", "Hi")]
    assert p.model == "gpt-4o-mini"
    assert p.temperature == pytest.approx(0.1)
    assert p.config == {"max_tokens": 64}


def test_a_missing_input_names_the_input_and_never_a_value(client):
    with pytest.raises(promptfs.RenderFailed) as raised:
        client.render("support/classifier", routing_key="k", other=SECRET)
    assert "user_input" in str(raised.value)
    assert SECRET not in str(raised.value)


def test_a_broken_prompt_fails_only_itself(client):
    with pytest.raises(promptfs.PromptBroken):
        client.render("support/broken", routing_key="k")
    client.render("support/classifier", routing_key="k", user_input="x")


def test_an_undeployed_prompt_is_not_found(client):
    with pytest.raises(promptfs.PromptNotDeployed):
        client.render("support/nope", routing_key="k")


def test_a_bad_bundle_fails_at_construction():
    with pytest.raises(ValueError):
        Client(bundle=b"{}")


def test_a_bundle_file_is_read_at_construction(tmp_path):
    path = tmp_path / "promptfs.bundle.json"
    path.write_bytes(bundle())
    assert Client(path).environment == "production"
    with pytest.raises(FileNotFoundError):
        Client(tmp_path / "missing.json")


def test_load_never_goes_backwards(client):
    assert client.load(bundle(time=1_796_515_300, commit="d00d"))
    newer = client.bundle_version
    assert not client.load(bundle())
    assert client.bundle_version == newer


def test_without_a_key_or_trace_a_random_key_warns_once(client):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        client.render("support/classifier", user_input="x")
        client.render("support/classifier", user_input="x")
    assert len([w for w in caught if "routing key" in str(w.message)]) == 1


def test_the_context_key_routes_like_an_explicit_one(client):
    token = promptfs.set_routing_key("ctx-7")
    try:
        implicit = client.render("support/classifier", user_input="x")
    finally:
        promptfs.client._routing_key.reset(token)
    explicit = client.render("support/classifier", routing_key="ctx-7", user_input="x")
    assert implicit.resolved_ref == explicit.resolved_ref


def test_the_current_span_gets_the_version_and_an_exposure_but_no_values(client, spans):
    spans.clear()
    tracer = trace.get_tracer("test")
    with tracer.start_as_current_span("llm-call") as span:
        p = client.render("support/classifier", user_input=SECRET)
        trace_key = format(span.get_span_context().trace_id, "032x")
    (finished,) = spans.get_finished_spans()
    assert finished.attributes["promptfs.prompt"] == "support/classifier"
    assert finished.attributes["promptfs.commit"] == p.commit
    assert finished.attributes["promptfs.source_oid"] == p.source_oid
    (event,) = [e for e in finished.events if e.name == "promptfs.exposure"]
    assert event.attributes["promptfs.ref"] == p.resolved_ref
    everything = json.dumps({**finished.attributes, **{e.name: dict(e.attributes) for e in finished.events}})
    assert SECRET not in everything
    # The trace id was the routing key.
    assert client.render("support/classifier", routing_key=trace_key, user_input="x").resolved_ref == p.resolved_ref


def test_telemetry_can_be_switched_off(client, spans, monkeypatch):
    monkeypatch.setenv("PROMPTFS_TELEMETRY", "off")
    spans.clear()
    with trace.get_tracer("test").start_as_current_span("llm-call"):
        client.render("support/classifier", user_input="x")
    (finished,) = spans.get_finished_spans()
    assert not any(k.startswith("promptfs.") for k in finished.attributes)


def test_extensions_add_attributes_listen_and_record_feedback(spans):
    seen = []
    client = Client(bundle=bundle(), span_attributes=lambda p: {"tenant": "acme"})
    client.on_render(lambda result, elapsed: seen.append((result.prompt, elapsed >= 0)))
    spans.clear()
    with trace.get_tracer("test").start_as_current_span("llm-call"):
        client.render("support/classifier", user_input="x")
        client.feedback("helpful", 1)
    (finished,) = spans.get_finished_spans()
    assert finished.attributes["tenant"] == "acme"
    assert seen == [("support/classifier", True)]
    (evaluation,) = [e for e in finished.events if e.name == "gen_ai.evaluation.result"]
    assert evaluation.attributes["gen_ai.evaluation.name"] == "helpful"
    assert evaluation.attributes["gen_ai.evaluation.score.value"] == 1.0


def test_a_failing_listener_never_fails_the_render(client):
    client.on_render(lambda result, elapsed: 1 / 0)
    client.render("support/classifier", routing_key="k", user_input="x")
