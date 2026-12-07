"""The arguments OpenAI's Python SDK takes, from a render. No dependency on `openai`.

    from openai import OpenAI
    from promptfs.openai import chat_completion_args

    p = client.render_messages("support/classifier", user_input=msg)
    OpenAI().chat.completions.create(**chat_completion_args(p))

`config` from the frontmatter is passed as written (D-033): it is the author's, and its keys are
the provider's. Anything passed here as a keyword wins over the prompt.
"""

from typing import Any, Dict, List

from ._messages import messages_of
from .client import Result

__all__ = ["chat_messages", "chat_completion_args", "responses_args"]


def chat_messages(result: Result) -> List[Dict[str, str]]:
    """The messages as Chat Completions takes them: `[{"role", "content"}]`."""
    return [{"role": m.role, "content": m.content} for m in messages_of(result)]


def _settings(result: Result) -> Dict[str, Any]:
    settings: Dict[str, Any] = dict(result.config)
    if result.model is not None:
        settings["model"] = result.model
    if result.temperature is not None:
        settings["temperature"] = result.temperature
    return settings


def chat_completion_args(result: Result, **overrides: Any) -> Dict[str, Any]:
    """Keyword arguments for `client.chat.completions.create`."""
    return {**_settings(result), "messages": chat_messages(result), **overrides}


def responses_args(result: Result, **overrides: Any) -> Dict[str, Any]:
    """Keyword arguments for `client.responses.create`: the messages go in `input`."""
    return {**_settings(result), "input": chat_messages(result), **overrides}
