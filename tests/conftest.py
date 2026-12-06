"""Shared fixtures for the Python dataset-publishing script test suite."""

import os
import sys

import pytest


def _make_scenario(lid, name, entries, **extra):
    """Build a minimal scenario dict matching the API/dataset schema."""
    s = {
        "leaderboardId": lid,
        "scenarioName": name,
        "counts": {"entries": entries},
    }
    s.update(extra)
    return s


@pytest.fixture
def mock_login_response():
    """Successful login response payload."""
    return {
        "auth": {
            "jwt": "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.fakepayload.fakesig",
            "otherField": "value",
        }
    }


@pytest.fixture
def mock_friends_response():
    """Friends leaderboard response for a single scenario."""
    return [
        {
            "webappUsername": "testuser",
            "steamAccountName": "testuser_steam",
            "rank": 150,
            "score": 1234.5,
            "attributes": {"epoch": "1747000000000"},
        },
        {
            "webappUsername": "friend1",
            "steamAccountName": "friend1_steam",
            "rank": 100,
            "score": 1500.0,
            "attributes": {"epoch": "1746900000000"},
        },
        {
            "webappUsername": "",
            "steamAccountName": "friend2_steam",
            "rank": 300,
            "score": 1100.0,
            "attributes": {"epoch": "1746800000000"},
        },
    ]


@pytest.fixture
def mock_popular_page():
    """A single page response from the scenarios/popular endpoint."""
    return {
        "data": [
            _make_scenario("lid-a", "Scenario A", 5000),
            _make_scenario("lid-b", "Scenario B", 3000),
        ],
        "total": 2,
    }


@pytest.fixture(autouse=True)
def add_project_root():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    if root not in sys.path:
        sys.path.insert(0, root)
