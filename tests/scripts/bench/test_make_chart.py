from __future__ import annotations

import json
import re

from scripts.bench.make_chart import API_OUT, API_RESULTS, API_ROWS, OUT, RESULTS, render, render_api


def test_committed_chart_matches_committed_results() -> None:
    assert render(json.loads(RESULTS.read_text())) == OUT.read_text()


def test_committed_api_chart_matches_committed_results() -> None:
    assert render_api(json.loads(API_RESULTS.read_text())) == API_OUT.read_text()


def test_render_api_orders_rows_descending_by_peak_rate() -> None:
    data = json.loads(API_RESULTS.read_text())
    svg = render_api(data)
    labels = re.findall(r'<text class="label"[^>]*>([^<]+)</text>', svg)
    rates = {(r["cell"], r["workers"]): r["vins_per_second"] for r in data["records"] if r["corpus"] == "ny-sorted"}
    label_to_cell = dict(API_ROWS)
    peaks = [max(rates[label_to_cell[lbl], w] for w in (1, 4, 8)) for lbl in labels]
    assert peaks == sorted(peaks, reverse=True)
