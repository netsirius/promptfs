"""PromptFS: Git-managed prompts, rendered in your own process.

    from promptfs import Client

    client = Client("promptfs.bundle.json")
    p = client.render("support/classifier", user_input=msg, customer_tier="gold")
    p.body, p.model, p.resolved_ref, p.commit

The bundle file comes from `promptfs bundle --env production --out promptfs.bundle.json`, run
in CI against your prompt repository: no PromptFS server is needed. The compiled Rust core
does the routing and the rendering (`promptfs._core`), the same code the CLI and the optional
server run. This package adds what is Python-shaped: loading and swapping the
bundle, deriving the routing key, and stamping the version on your OpenTelemetry spans.
"""

from ._core import PromptBroken, PromptFSError, PromptNotDeployed, RenderFailed
from .client import Client, Message, Result, set_routing_key

__all__ = [
    "Client",
    "Message",
    "PromptBroken",
    "PromptFSError",
    "PromptNotDeployed",
    "RenderFailed",
    "Result",
    "set_routing_key",
]
