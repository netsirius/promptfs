"""The one rule every adapter shares: what a result's messages are."""

from typing import List

from .client import Message, Result


def messages_of(result: Result) -> List[Message]:
    """The result's chat messages; a `render()` body is one user message, as in D-035."""
    if result.messages is not None:
        return list(result.messages)
    return [Message(role="user", content=result.body or "")]
