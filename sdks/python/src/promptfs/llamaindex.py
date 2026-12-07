"""LlamaIndex: a render as LlamaIndex chat messages. Needs `llama-index-core`
(`pip install "promptfs[llamaindex]"`).

    from promptfs.llamaindex import to_chat_messages

    p = client.render_messages("support/classifier", user_input=msg)
    OpenAI(model=p.model).chat(to_chat_messages(p))
"""

from typing import List

from llama_index.core.llms import ChatMessage, MessageRole

from ._messages import messages_of
from .client import Result

__all__ = ["to_chat_messages"]

_ROLES = {
    "system": MessageRole.SYSTEM,
    "user": MessageRole.USER,
    "assistant": MessageRole.ASSISTANT,
}


def to_chat_messages(result: Result) -> List[ChatMessage]:
    """The render as `ChatMessage`s. The version is on the span (D-038), not in
    `additional_kwargs`, which LlamaIndex's OpenAI integration sends to the API as is."""
    return [ChatMessage(role=_ROLES[m.role], content=m.content) for m in messages_of(result)]
