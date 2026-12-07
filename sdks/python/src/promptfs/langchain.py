"""LangChain: a render as LangChain messages, and a prompt as a Runnable. Needs
`langchain-core` (`pip install "promptfs[langchain]"`).

    from promptfs.langchain import prompt_runnable

    chain = prompt_runnable(client, "support/classifier") | ChatOpenAI(model="gpt-4o-mini")
    chain.invoke({"user_input": msg})

The render runs in-process through the same client, so routing, `resolved_ref` and the
OpenTelemetry stamp behave exactly as with `client.render_messages`.
"""

from typing import Any, Dict, List, Mapping, Optional

from langchain_core.messages import AIMessage, BaseMessage, HumanMessage, SystemMessage
from langchain_core.prompt_values import ChatPromptValue
from langchain_core.runnables import Runnable, RunnableLambda

from ._messages import messages_of
from .client import Client, Result

__all__ = ["to_messages", "prompt_runnable"]

_CLASSES = {"system": SystemMessage, "user": HumanMessage, "assistant": AIMessage}


def to_messages(result: Result) -> List[BaseMessage]:
    """The render as LangChain messages. The version is on the span (D-038), not on the
    messages: provider integrations forward message fields they do not know."""
    return [_CLASSES[m.role](content=m.content) for m in messages_of(result)]


def prompt_runnable(
    client: Client,
    prompt: str,
    *,
    routing_key: Optional[str] = None,
    routing_attributes: Optional[Mapping[str, str]] = None,
) -> Runnable[Dict[str, Any], ChatPromptValue]:
    """A Runnable that takes the prompt's variables and returns its messages as a prompt value,
    so it composes with `|` like a `ChatPromptTemplate`."""

    def render(variables: Dict[str, Any]) -> ChatPromptValue:
        result = client.render_messages(
            prompt, routing_key=routing_key, routing_attributes=routing_attributes, **variables
        )
        return ChatPromptValue(messages=to_messages(result))

    return RunnableLambda(render, name=f"promptfs:{prompt}")
