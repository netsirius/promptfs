"""The Python-facing client: bundle lifecycle, routing key, telemetry.

Rendering itself happens in `promptfs._core`. Nothing here turns a prompt into text
(invariant 8), and nothing here ever sends render variables anywhere (invariant 2).
"""

from __future__ import annotations

import contextvars
import json
import os
import threading
import uuid
import warnings
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, Iterable, List, Mapping, Optional, Tuple, Union

from . import _telemetry
from ._core import Bundle

PathLike = Union[str, "os.PathLike[str]"]
Attributes = Mapping[str, Union[str, int, float, bool]]

_routing_key: contextvars.ContextVar[Optional[str]] = contextvars.ContextVar(
    "promptfs_routing_key", default=None
)


def set_routing_key(key: Optional[str]) -> contextvars.Token:
    """Sets the routing key for renders in the current context (a request, a task).

    Used when there is no OpenTelemetry trace to take it from. Returns the token to reset it.
    """
    return _routing_key.set(key)


@dataclass(frozen=True)
class Message:
    role: str
    content: str


@dataclass(frozen=True)
class Result:
    """One render. `resolved_ref` and `commit` say which version produced it (invariant 4)."""

    prompt: str
    environment: str
    body: Optional[str]
    messages: Optional[List[Message]]
    model: Optional[str]
    temperature: Optional[float]
    config: Dict[str, Any]
    resolved_ref: str
    commit: str
    source_oid: str
    bundle_version: str
    #: The deployment's `experiment:` name, when it has one (D-048).
    experiment: Optional[str]
    #: The raw prompt file. An escape hatch with no guarantees past this point.
    source: str
    _attributes: Tuple[Tuple[str, str], ...] = field(repr=False, default=())

    def attributes(self) -> Dict[str, str]:
        """The `promptfs.*` attributes, for a span you create after the render."""
        return dict(self._attributes)


#: A listener receives each result and how long the render took. Never the variables.
Listener = Callable[[Result, float], None]


class Client:
    """Renders prompts from a bundle held in memory.

    The bundle is read once, here: a missing or invalid file fails at startup, never on the
    first render. After that a render never fails because PromptFS is unreachable (D-010).
    """

    def __init__(
        self,
        bundle_path: Optional[PathLike] = None,
        *,
        bundle: Optional[bytes] = None,
        span_attributes: Optional[Callable[[Result], Attributes]] = None,
    ) -> None:
        if (bundle_path is None) == (bundle is None):
            raise TypeError("give exactly one of bundle_path or bundle")
        self._path = bundle_path
        data = bundle if bundle is not None else _read(bundle_path)
        self._bundle = Bundle.from_json(data)
        self._swap_lock = threading.Lock()
        self._listeners: List[Listener] = []
        self._span_attributes = span_attributes
        self._warned_random_key = False

    @property
    def environment(self) -> str:
        return self._bundle.environment

    @property
    def bundle_version(self) -> str:
        return self._bundle.version

    def load(self, data: bytes) -> bool:
        """Swaps in a new bundle if it is newer than the one being served (D-034).

        Returns whether it was swapped. A render already running finishes on the bundle it
        started with: the swap replaces a reference, it never mutates a bundle.
        """
        candidate = Bundle.from_json(data)
        with self._swap_lock:
            if not self._bundle.is_superseded_by(candidate):
                return False
            self._bundle = candidate
            return True

    def reload(self) -> bool:
        """Re-reads the bundle file given at construction and swaps it in if newer."""
        if self._path is None:
            raise TypeError("this client was built from bytes; use load()")
        return self.load(_read(self._path))

    def on_render(self, listener: Listener) -> Listener:
        """Registers a listener called after every successful render. Usable as a decorator."""
        self._listeners.append(listener)
        return listener

    def render(
        self,
        prompt: str,
        /,
        *,
        routing_key: Optional[str] = None,
        routing_attributes: Optional[Mapping[str, str]] = None,
        **variables: Any,
    ) -> Result:
        """Renders `prompt` as one string.

        `routing_attributes` (`{"plan": "pro"}`) select a segment of a `strategy: match`
        deployment (D-048). Like the variables, they are never logged or sent anywhere.
        """
        return self._render(prompt, routing_key, routing_attributes, variables, messages=False)

    def render_messages(
        self,
        prompt: str,
        /,
        *,
        routing_key: Optional[str] = None,
        routing_attributes: Optional[Mapping[str, str]] = None,
        **variables: Any,
    ) -> Result:
        """Renders `prompt` as chat messages, split on its `role()` calls (D-035)."""
        return self._render(prompt, routing_key, routing_attributes, variables, messages=True)

    def feedback(self, name: str, value: Union[float, int, bool, str]) -> None:
        """Records a score or an outcome on the current span, as an OpenTelemetry GenAI
        evaluation event. Your backend groups it by the version stamped on the same trace."""
        _telemetry.feedback(name, value)

    def _render(
        self,
        prompt: str,
        routing_key: Optional[str],
        routing_attributes: Optional[Mapping[str, str]],
        variables: Dict[str, Any],
        messages: bool,
    ) -> Result:
        # ponytail: variables cross into Rust as JSON. Microseconds for a prompt's inputs;
        # a direct dict conversion is the upgrade if a profile ever shows it.
        payload = json.dumps(variables, default=str)
        key = routing_key or self._derive_key()
        bundle = self._bundle
        started = _telemetry.now()
        attributes = None
        if routing_attributes:
            # Strings only, as the rules compare text: a number would silently never match.
            for name, value in routing_attributes.items():
                if not isinstance(value, str):
                    raise TypeError(f"routing attribute {name!r} must be a str")
            attributes = list(routing_attributes.items())
        raw = bundle.render(prompt, key, payload, messages, attributes)
        elapsed = _telemetry.now() - started
        result = _to_result(raw)
        extra = self._extra_attributes(result)
        _telemetry.stamp(result.attributes(), extra, elapsed)
        for listener in list(self._listeners):
            try:
                listener(result, elapsed)
            except Exception:  # a listener must never fail a render
                pass
        return result

    def _derive_key(self) -> str:
        # Order is invariant 4: explicit, then the trace id, then the context, then random.
        trace_id = _telemetry.current_trace_id()
        if trace_id:
            return trace_id
        key = _routing_key.get()
        if key:
            return key
        if not self._warned_random_key:
            self._warned_random_key = True
            warnings.warn(
                "promptfs: no routing key, no OpenTelemetry trace and no set_routing_key(); "
                "using a random key, so a retry may get another version",
                RuntimeWarning,
                stacklevel=4,
            )
        return uuid.uuid4().hex

    def _extra_attributes(self, result: Result) -> Attributes:
        if self._span_attributes is None:
            return {}
        try:
            return dict(self._span_attributes(result))
        except Exception:
            return {}


def _read(path: Optional[PathLike]) -> bytes:
    assert path is not None
    with open(path, "rb") as file:
        return file.read()


def _to_result(raw: Dict[str, Any]) -> Result:
    messages: Optional[Iterable[Dict[str, str]]] = raw.get("messages")
    return Result(
        prompt=raw["prompt"],
        environment=raw["environment"],
        body=raw.get("body"),
        messages=[Message(m["role"], m["content"]) for m in messages] if messages is not None else None,
        model=raw["model"],
        temperature=raw["temperature"],
        config=json.loads(raw["config_json"]),
        resolved_ref=raw["resolved_ref"],
        commit=raw["commit"],
        source_oid=raw["blob"],
        bundle_version=raw["bundle_version"],
        source=raw["source"],
        experiment=dict(raw["attributes"]).get("promptfs.experiment"),
        _attributes=tuple(raw["attributes"]),
    )
