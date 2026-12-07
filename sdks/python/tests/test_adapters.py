"""The framework adapters turn one render into each framework's own types, unchanged."""

import json

from promptfs import Client

SOURCE = """---
name: classifier
model: gpt-4o-mini
temperature: 0.1
config:
  max_tokens: 64
inputs: [user_input]
---
{{ role("system") }}Classify.{{ role("user") }}{{ user_input }}"""


def make_client():
    return Client(bundle=make_client_bundle().encode())


def make_client_bundle():
    data = {
        "format": 1,
        "env": "production",
        "version": "fnv1a64:0000000000000001",
        "from_commit": "c0ffee",
        "from_commit_time": 1,
        "prompts": {
            "support/classifier": {
                "strategy": "weighted",
                "targets": [
                    {"ref": "tags/v1", "weight": 1, "commit": "aaa", "blob": "b1", "source": SOURCE}
                ],
            }
        },
    }
    return json.dumps(data)


def test_openai_chat_completion_args_carry_the_prompts_settings():
    from promptfs.openai import chat_completion_args, responses_args

    p = make_client().render_messages("support/classifier", user_input="Refund?", routing_key="k")
    args = chat_completion_args(p)
    assert args == {
        "model": "gpt-4o-mini",
        "temperature": 0.1,
        "max_tokens": 64,
        "messages": [
            {"role": "system", "content": "Classify."},
            {"role": "user", "content": "Refund?"},
        ],
    }
    assert chat_completion_args(p, temperature=0)["temperature"] == 0
    assert responses_args(p)["input"] == args["messages"]


def test_openai_a_body_is_one_user_message():
    from promptfs.openai import chat_messages

    p = make_client().render("support/classifier", user_input="Refund?", routing_key="k")
    assert chat_messages(p) == [{"role": "user", "content": "Classify.Refund?"}]


def test_langchain_messages_and_runnable():
    from langchain_core.messages import HumanMessage, SystemMessage
    from langchain_core.prompt_values import ChatPromptValue
    from langchain_core.runnables import RunnableLambda

    from promptfs.langchain import prompt_runnable, to_messages

    client = make_client()
    p = client.render_messages("support/classifier", user_input="Refund?", routing_key="k")
    assert to_messages(p) == [SystemMessage("Classify."), HumanMessage("Refund?")]

    # Composes with `|` like a ChatPromptTemplate: the next step receives the prompt value.
    seen = []
    chain = prompt_runnable(client, "support/classifier", routing_key="k") | RunnableLambda(
        lambda value: seen.append(value) or "ok"
    )
    assert chain.invoke({"user_input": "Refund?"}) == "ok"
    assert isinstance(seen[0], ChatPromptValue)
    assert [m.content for m in seen[0].to_messages()] == ["Classify.", "Refund?"]


def test_llamaindex_chat_messages():
    from llama_index.core.llms import MessageRole

    from promptfs.llamaindex import to_chat_messages

    p = make_client().render_messages("support/classifier", user_input="Refund?", routing_key="k")
    messages = to_chat_messages(p)
    assert [(m.role, m.content) for m in messages] == [
        (MessageRole.SYSTEM, "Classify."),
        (MessageRole.USER, "Refund?"),
    ]
    assert messages[0].additional_kwargs == {}


def test_importing_promptfs_does_not_import_a_framework():
    import subprocess
    import sys

    code = "import promptfs, sys; print(any(m.split('.')[0] in ('langchain_core', 'llama_index') for m in sys.modules))"
    out = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=True)
    assert out.stdout.strip() == "False"


def test_routing_attributes_select_a_segment_and_the_experiment_travels():
    data = json.loads(make_client_bundle())
    data["prompts"]["support/classifier"].update(
        {
            "strategy": "match",
            "experiment": "tone-1",
            "rules": [
                {
                    "when": {"plan": ["pro"]},
                    "targets": [
                        {"ref": "heads/pro", "weight": 1, "commit": "ppp", "blob": "b9", "source": SOURCE}
                    ],
                }
            ],
        }
    )
    client = Client(bundle=json.dumps(data).encode())
    pro = client.render("support/classifier", routing_key="k", routing_attributes={"plan": "pro"}, user_input="x")
    free = client.render("support/classifier", routing_key="k", user_input="x")
    assert (pro.resolved_ref, free.resolved_ref) == ("heads/pro", "tags/v1")
    assert pro.experiment == "tone-1"
    assert pro.attributes()["promptfs.experiment"] == "tone-1"
    import pytest

    with pytest.raises(TypeError):
        client.render("support/classifier", routing_key="k", routing_attributes={"plan": 1}, user_input="x")


def test_a_target_renders_the_knowledge_it_ships_with():
    data = json.loads(make_client_bundle())
    target = data["prompts"]["support/classifier"]["targets"][0]
    target["source"] = '---\nname: classifier\n---\nPolicy: {{ knowledge("billing/refunds") }}{% include "sign" %}'
    target["knowledge"] = {"billing/refunds": "---\ntype: policy\n---\n30 days.\n"}
    target["partials"] = {"sign": " -- Support"}
    client = Client(bundle=json.dumps(data).encode())
    assert client.render("support/classifier", routing_key="k").body == "Policy: 30 days. -- Support"
