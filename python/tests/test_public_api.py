"""Public API surface: intended exports and forbidden extra names."""

from __future__ import annotations

import pytest

import data_flow_control


def test_public_exports():
    expected = {
        "create_agent",
        "dfc",
        "Dialect",
        "langchain_dfc",
        "Policy",
        "PolicyMessage",
        "ExecutionOutcome",
        "Resolution",
        "RewriteOptions",
        "UiUpdateMode",
        "PassantRewriteError",
        "UiViolationEvent",
        "RetryFailure",
        "RetryViolation",
        "ToolOutput",
        "ToolProvenance",
    }
    assert set(data_flow_control.__all__) == expected


def test_langchain_exports_are_available():
    pytest.importorskip("langchain")
    assert callable(data_flow_control.create_agent)
    assert callable(data_flow_control.langchain_dfc)


def test_forbidden_names_not_exported():
    forbidden = {
        "SQLRewriter",
        "DFCPolicy",
        "AggregateDFCPolicy",
        "AggregatePolicy",
        "INVALIDATE",
        "UDF",
        "LLM",
        "compat",
        "connect",
        "wrap",
        "Connection",
        "Planner",
        "SUPPORTED_DIALECTS",
    }
    exported = set(dir(data_flow_control))
    assert forbidden.isdisjoint(exported)
