"""OpenTelemetry, used only if the application already has it. See D-038 and D-039.

The SDK depends on the OpenTelemetry *API* alone and never configures an exporter: if the
application set up OpenTelemetry, the attributes reach its backend; if it did not, every call
here is a no-op. Telemetry can never fail or slow a render beyond setting a few attributes.

Environment switches:
    PROMPTFS_TELEMETRY=off          nothing is emitted
    PROMPTFS_EXPOSURE_EVENTS=off    no `promptfs.exposure` span event
"""

from __future__ import annotations

import os
import time
from typing import Mapping, Optional, Union

try:
    from opentelemetry import trace as _trace
except ImportError:  # the application does not use OpenTelemetry
    _trace = None

EXPOSURE_EVENT = "promptfs.exposure"
RENDER_DURATION = "promptfs.render.duration_ms"
EVALUATION_EVENT = "gen_ai.evaluation.result"

now = time.perf_counter


def _enabled() -> bool:
    return _trace is not None and os.environ.get("PROMPTFS_TELEMETRY", "on").lower() != "off"


def _recording_span():
    if not _enabled():
        return None
    span = _trace.get_current_span()
    return span if span.is_recording() else None


def current_trace_id() -> Optional[str]:
    """The active trace id as 32 hex digits, or None. Used as the routing key (D-011)."""
    if _trace is None:
        return None
    context = _trace.get_current_span().get_span_context()
    if not context.is_valid:
        return None
    return format(context.trace_id, "032x")


def stamp(attributes: Mapping[str, str], extra: Mapping[str, object], elapsed: float) -> None:
    """Puts the version on the current span and records the exposure."""
    try:
        span = _recording_span()
        if span is None:
            return
        span.set_attributes(dict(attributes))
        if extra:
            span.set_attributes(dict(extra))
        if os.environ.get("PROMPTFS_EXPOSURE_EVENTS", "on").lower() != "off":
            event = dict(attributes)
            event[RENDER_DURATION] = elapsed * 1000.0
            span.add_event(EXPOSURE_EVENT, event)
    except Exception:  # telemetry must never fail a render
        pass


def feedback(name: str, value: Union[float, int, bool, str]) -> None:
    try:
        span = _recording_span()
        if span is None:
            return
        attributes = {"gen_ai.evaluation.name": name}
        if isinstance(value, bool) or isinstance(value, str):
            attributes["gen_ai.evaluation.score.label"] = str(value).lower()
        else:
            attributes["gen_ai.evaluation.score.value"] = float(value)
        span.add_event(EVALUATION_EVENT, attributes)
    except Exception:
        pass
