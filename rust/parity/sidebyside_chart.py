#!/usr/bin/env python3
"""Turn sidebyside.json (from sidebyside.py) into one HTML page: headline ratios, a chart per
measure (each with its own scale), and the full table.

  python3 -I sidebyside_chart.py <sidebyside.json> <quality.json> <out.html>

quality.json: {"labeled": {"node": {"r1":..,"r5":..,"r10":..,"mrr":..}, "rust-minilm": {..}, "rust-leaf": {..}},
               "auto": {...}, "n": 50}
Every ratio on the page is computed here from the measurements; none is typed in.
"""
import html
import json
import sys

data = json.load(open(sys.argv[1]))
qual = json.load(open(sys.argv[2]))
OUT = sys.argv[3]
E = data["editions"]
EDS = [("node", "v1 Node"), ("rust-minilm", "v2 Rust, MiniLM"), ("rust-leaf", "v2 Rust, leaf model")]
SLOT = {"node": "--series-1", "rust-minilm": "--series-2", "rust-leaf": "--series-3"}


def inst(ed):
    i = data["install_mb"]
    if ed == "node":
        return i["node_runtime"] + i["node_modules"] + i["model_minilm"]
    if ed == "rust-minilm":
        return i["rust_binary"] + i["model_minilm"]
    return i["rust_binary"] + i["model_minilm"] + i["model_leaf"]


def disk(ed):
    d = data["disk_mb"]
    if ed == "node":
        return d["v1_tables"]
    if ed == "rust-minilm":
        return d["v1_tables"] + d["v2_extra_tables"]
    return d["v1_tables"] + d["v2_extra_tables"] + d["leaf_vectors"]


S = data["editions"]["node"]["load_sessions"]["sessions"]
# (title, unit, value(ed), p95(ed) or None, lower is better, note)
MEASURES = [
    ("Session startup", "ms", lambda e: E[e]["startup_ms"]["p50"], lambda e: E[e]["startup_ms"]["p95"], True,
     "Spawn to the MCP initialize reply, %d runs." % E["node"]["startup_ms"]["n"]),
    ("First answer, nothing running", "ms", lambda e: E[e]["cold_first_search_ms"]["p50"], lambda e: E[e]["cold_first_search_ms"]["p95"], True,
     "Spawn to the first memory_search reply. Rust includes starting the daemon and loading the model."),
    ("memory_resume", "ms", lambda e: E[e]["memory_resume_ms"]["p50"], lambda e: E[e]["memory_resume_ms"]["p95"], True,
     "One warm session, %d calls." % E["node"]["memory_resume_ms"]["n"]),
    ("memory_search", "ms", lambda e: E[e]["memory_search_ms"]["p50"], lambda e: E[e]["memory_search_ms"]["p95"], True,
     "One warm session, %d different queries." % E["node"]["memory_search_ms"]["n"]),
    ("memory_save", "ms", lambda e: E[e]["memory_save_ms"]["p50"], lambda e: E[e]["memory_save_ms"]["p95"], True,
     "One warm session, %d new notes." % E["node"]["memory_save_ms"]["n"]),
    ("Search with %d sessions at once" % S, "ms", lambda e: E[e]["load_sessions"]["search_ms"]["p50"], lambda e: E[e]["load_sessions"]["search_ms"]["p95"], True,
     "%d sessions, 20 searches each, all at the same time." % S),
    ("RAM, one session idle", "MB", lambda e: E[e]["ram_mb_idle_after_work"], None, True,
     "Resident memory after the calls above. Rust counts the relay plus the shared daemon."),
    ("RAM, %d sessions busy (peak)" % S, "MB", lambda e: E[e]["load_sessions"]["ram_mb_peak"], None, True,
     "Peak resident memory while %d sessions search. Node runs one process per session." % S),
    ("CPU per search, %d sessions" % S, "ms", lambda e: E[e]["load_sessions"]["cpu_ms_per_search"], None, True,
     "CPU time used per search while %d sessions search at once." % S),
    ("CPU while idle", "% of a core", lambda e: E[e]["cpu_pct_idle"], None, True,
     "Sessions open, no calls, over 30 s."),
    ("Install size", "MB", inst, None, True, "Program plus the models it needs."),
    ("Store on disk", "MB", disk, None, True, "Tables each edition keeps for {:,} memories.".format(data["memories"])),
    ("Search quality (MRR)", "", lambda e: qual["labeled"][e]["mrr"], None, False,
     "Mean reciprocal rank on %d hand-labeled queries. Higher is better." % qual["n"]),
]


def fmt(v, unit=""):
    if v is None:
        return ""
    if unit == "" and v < 1:
        return "%.3f" % v
    if v >= 100:
        s = "{:,.0f}".format(v)
    elif v >= 10:
        s = "%.1f" % v
    else:
        s = "%.2f" % v
    return s + ("" if unit in ("", "% of a core") else " " + unit) + ("%" if unit == "% of a core" else "")


def ratio(a, b):
    return a / b if b else float("inf")


node, rust = "node", "rust-minilm"
heads = [
    ("%.0fx" % ratio(E[node]["startup_ms"]["p50"], E[rust]["startup_ms"]["p50"]), "faster session startup",
     "%s against %s" % (fmt(E[node]["startup_ms"]["p50"], "ms"), fmt(E[rust]["startup_ms"]["p50"], "ms"))),
    ("%.0f%%" % ((1 - ratio(E[rust]["load_sessions"]["ram_mb_peak"], E[node]["load_sessions"]["ram_mb_peak"])) * 100),
     "less RAM with %d sessions busy" % S,
     "%s against %s" % (fmt(E[node]["load_sessions"]["ram_mb_peak"], "MB"), fmt(E[rust]["load_sessions"]["ram_mb_peak"], "MB"))),
    ("%.1fx" % ratio(E[node]["load_sessions"]["cpu_ms_per_search"], E[rust]["load_sessions"]["cpu_ms_per_search"]), "less CPU per search",
     "%s against %s of CPU" % (fmt(E[node]["load_sessions"]["cpu_ms_per_search"], "ms"), fmt(E[rust]["load_sessions"]["cpu_ms_per_search"], "ms"))),
    ("%.0fx" % ratio(inst(node), inst(rust)), "smaller install", "%s against %s" % (fmt(inst(node), "MB"), fmt(inst(rust), "MB"))),
]

W, LABEL_W, BAR_H, GAP, PAD_R = 340, 128, 18, 2, 92


def panel(title, unit, val, p95, lower, note):
    vals = {e: val(e) for e, _ in EDS}
    mx = max(vals.values()) or 1
    plot_w = W - LABEL_W - PAD_R
    h = len(EDS) * (BAR_H + GAP) + 8
    rows = []
    for i, (e, name) in enumerate(EDS):
        v = vals[e]
        y = 4 + i * (BAR_H + GAP)
        bw = max(2.0, v / mx * plot_w)
        p = p95(e) if p95 else None
        tip = "%s: %s%s" % (name, fmt(v, unit), (", p95 " + fmt(p, unit)) if p is not None else "")
        rows.append(
            '<g class="bar" data-tip="%s">'
            '<rect class="hit" x="0" y="%d" width="%d" height="%d" fill="transparent"/>'
            '<text class="cat" x="%d" y="%.1f" text-anchor="end">%s</text>'
            '<path d="M%d,%d h%.1f a4,4 0 0 1 4,4 v%d a4,4 0 0 1 -4,4 h-%.1f z" fill="var(%s)"/>'
            '<text class="val" x="%.1f" y="%.1f">%s</text></g>' % (
                html.escape(tip), y, W, BAR_H, LABEL_W - 8, y + BAR_H / 2 + 4, html.escape(name),
                LABEL_W, y, max(0.0, bw - 4), BAR_H - 8, max(0.0, bw - 4), SLOT[e],
                LABEL_W + bw + 6, y + BAR_H / 2 + 4, html.escape(fmt(v, unit) + (" (p95 " + fmt(p, unit) + ")" if p is not None else ""))))
    base = '<line class="base" x1="%d" x2="%d" y1="2" y2="%d"/>' % (LABEL_W, LABEL_W, h - 2)
    better = "lower is better" if lower else "higher is better"
    return ('<figure class="panel"><figcaption><b>%s</b> <span>%s</span></figcaption>'
            '<svg viewBox="0 0 %d %d" width="%d" height="%d" role="img" aria-label="%s">%s%s</svg>'
            '<p class="note">%s</p></figure>' % (html.escape(title), better, W, h, W, h, html.escape(title), base, "".join(rows), html.escape(note)))


def table():
    head = "".join("<th>%s</th>" % html.escape(n) for _, n in EDS)
    out = ["<table><thead><tr><th>Measure</th>%s<th>Times better, v2 MiniLM against v1</th></tr></thead><tbody>" % head]
    for title, unit, val, p95, lower, _ in MEASURES:
        cells = []
        for e, _ in EDS:
            p = p95(e) if p95 else None
            cells.append("<td>%s%s</td>" % (fmt(val(e), unit), ("<br><small>p95 %s</small>" % fmt(p, unit)) if p is not None else ""))
        a, b = val("node"), val("rust-minilm")
        if a and b:
            cell = "%.2fx" % (ratio(a, b) if lower else ratio(b, a))
        else:
            cell = "under 1% of a core for both" if unit == "% of a core" else ""
        out.append("<tr><th>%s</th>%s<td>%s</td></tr>" % (html.escape(title), "".join(cells), cell))
    for setname, label in (("labeled", "hand-labeled"), ("auto", "auto-generated")):
        for k, kl in (("r1", "found at #1"), ("r5", "in the top 5")):
            cells = "".join("<td>%d of %d</td>" % (qual[setname][e][k], qual["n"]) for e, _ in EDS)
            out.append("<tr><th>%s queries, %s</th>%s<td></td></tr>" % (label.capitalize(), kl, cells))
    out.append("</tbody></table>")
    return "".join(out)


ld = data["load"]
rounds = ld["latency_rounds_1min"]
page = """<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>thinktank v1 against v2, side by side</title>
<style>
.viz-root {{ color-scheme: light; --surface-1:#ffffff; --surface-2:#f6f6f4; --text-primary:#191919; --text-secondary:#666666;
  --grid:#e4e4e0; --series-1:#257de0; --series-2:#f47230; --series-3:#00b894; }}
@media (prefers-color-scheme: dark) {{ :root:where(:not([data-theme="light"])) .viz-root {{ color-scheme: dark; --surface-1:#191919;
  --surface-2:#222220; --text-primary:#efefef; --text-secondary:#9c9c9c; --grid:#3a3a38; --series-1:#338ced; --series-2:#e76624; --series-3:#00a888; }} }}
:root[data-theme="dark"] .viz-root {{ color-scheme: dark; --surface-1:#191919; --surface-2:#222220; --text-primary:#efefef;
  --text-secondary:#9c9c9c; --grid:#3a3a38; --series-1:#338ced; --series-2:#e76624; --series-3:#00a888; }}
body {{ margin:0; }}
.viz-root {{ background:var(--surface-1); color:var(--text-primary); font:14px/1.45 -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; padding:28px 32px 40px; min-height:100vh; box-sizing:border-box; }}
h1 {{ font-size:22px; margin:0 0 4px; font-weight:650; }}
.sub {{ color:var(--text-secondary); margin:0 0 22px; max-width:980px; }}
.heads {{ display:flex; gap:14px; flex-wrap:wrap; margin-bottom:22px; }}
.head {{ background:var(--surface-2); border-radius:10px; padding:14px 18px; min-width:190px; }}
.head .n {{ font-size:30px; font-weight:700; line-height:1.1; }}
.head .l {{ font-weight:600; }}
.head .d {{ color:var(--text-secondary); font-size:12.5px; }}
.legend {{ display:flex; gap:18px; margin:0 0 14px; color:var(--text-secondary); }}
.legend i {{ display:inline-block; width:12px; height:12px; border-radius:3px; margin-right:6px; vertical-align:-1px; }}
.grid {{ display:grid; grid-template-columns:repeat(auto-fill, minmax(350px, 1fr)); gap:10px 22px; }}
.panel {{ margin:0; padding:10px 0 4px; border-top:1px solid var(--grid); }}
figcaption b {{ font-weight:600; }} figcaption span {{ color:var(--text-secondary); font-size:12px; margin-left:6px; }}
.panel svg {{ display:block; margin-top:6px; overflow:visible; }}
.cat {{ fill:var(--text-secondary); font-size:12px; }} .val {{ fill:var(--text-primary); font-size:12px; }}
.base {{ stroke:var(--grid); stroke-width:1; }}
.bar:hover path {{ opacity:.85; }}
.note {{ color:var(--text-secondary); font-size:12px; margin:4px 0 0; }}
h2 {{ font-size:16px; margin:30px 0 8px; }}
table {{ border-collapse:collapse; font-size:13px; }}
th, td {{ text-align:left; padding:6px 14px 6px 0; border-bottom:1px solid var(--grid); vertical-align:top; }}
td small {{ color:var(--text-secondary); }}
.foot {{ color:var(--text-secondary); font-size:12.5px; max-width:980px; margin-top:18px; }}
#tip {{ position:fixed; pointer-events:none; background:var(--text-primary); color:var(--surface-1); padding:5px 9px; border-radius:6px; font-size:12px; display:none; }}
</style></head>
<body><div class="viz-root">
<h1>thinktank v1 (Node) against v2 (Rust), side by side</h1>
<p class="sub">Same Mac, same {mem:,}-memory store (three copies of it), same queries and the same notes for every edition. Rust ran from the release build. Ratios below compare v1 with v2 on MiniLM, the default model.</p>
<div class="heads">{heads}</div>
<div class="legend">{legend}</div>
<div class="grid">{panels}</div>
<h2>All numbers</h2>
{table}
<p class="foot">Machine: {cpu}, {cores} cores, {ram} GB RAM, with other work running. Load average (1 minute) was {l0} at the start, {lmin} to {lmax} during the latency rounds and {l1} at the end; the latency calls ran in {nr} interleaved rounds so the load fell on every edition alike. Latency is measured from the MCP client, request to reply, over stdio. Search quality comes from the same store's ranked results: recall and mean reciprocal rank of the one memory each query was written for. Script: rust/parity/sidebyside.py.</p>
<div id="tip"></div>
</div>
<script>
const tip = document.getElementById('tip');
document.querySelectorAll('.bar').forEach(g => {{
  g.addEventListener('mousemove', ev => {{ tip.textContent = g.dataset.tip; tip.style.display = 'block'; tip.style.left = (ev.clientX + 12) + 'px'; tip.style.top = (ev.clientY + 12) + 'px'; }});
  g.addEventListener('mouseleave', () => {{ tip.style.display = 'none'; }});
}});
</script>
</body></html>
""".format(
    mem=data["memories"],
    heads="".join('<div class="head"><div class="n">%s</div><div class="l">%s</div><div class="d">%s</div></div>' % tuple(map(html.escape, h)) for h in heads),
    legend="".join('<span><i style="background:var(%s)"></i>%s</span>' % (SLOT[e], html.escape(n)) for e, n in EDS),
    panels="".join(panel(*m) for m in MEASURES),
    table=table(),
    cpu=html.escape(data["machine"]["cpu"]), cores=data["machine"]["cores"], ram=data["machine"]["ram_gb"],
    l0=ld["start"][0], l1=ld["end"][0], lmin=min(rounds), lmax=max(rounds), nr=len(rounds),
)
open(OUT, "w").write(page)
print("wrote", OUT)
