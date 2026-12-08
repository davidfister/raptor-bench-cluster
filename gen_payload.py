#!/usr/bin/env python3
"""Generate a fixed, reproducible set of link-to-link requests for ghz.

usage: gen_payload.py NETWORK.xml[.gz] [N] [SEED] [OUT]

Each request carries from_link_id / to_link_id AND the link coordinates, so
the Java server (link based) and the Rust server (coordinate based) get
the same input.
"""
import gzip
import json
import random
import sys
import xml.etree.ElementTree as ET

NETWORK = sys.argv[1]
N = int(sys.argv[2]) if len(sys.argv) > 2 else 10_000
SEED = int(sys.argv[3]) if len(sys.argv) > 3 else 42
OUT = sys.argv[4] if len(sys.argv) > 4 else "scripts/payload_fixed.json"

# Study area: only use links whose coordinate lies in this box.

# FROM Kyritz to Lübben (Spreewald)
#X_RANGE = (728_331, 836_331)
#Y_RANGE = (5_765_500, 5_870_998)

#AS IN RANDOMINT
X_RANGE = (790000, 796331)
Y_RANGE = (5822004, 5826004)

DEP_RANGE_S = (0 * 3600, 20 * 3600)  # 00:00 - 20:00
NS = 1_000_000_000
LINK_MODE = "car"


def link_coord(a, b):
    """Coordinate representing a link. MATSim's Link.getCoord() is the
    midpoint of from- and to-node. Change here if the Java server derives
    the coordinate differently (e.g. to-node)."""
    return ((a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0)


def read_network(path):
    nodes, links = {}, []
    opener = gzip.open if path.endswith(".gz") else open
    with opener(path, "rb") as f:
        for _, el in ET.iterparse(f):
            if el.tag == "node":
                nodes[el.get("id")] = (float(el.get("x")), float(el.get("y")))
            elif el.tag == "link":
                if LINK_MODE in el.get("modes", "").split(","):
                    links.append((el.get("id"), el.get("from"), el.get("to")))
            el.clear()
    return nodes, links


nodes, links = read_network(NETWORK)

eligible = []
for lid, a, b in links:
    x, y = link_coord(nodes[a], nodes[b])
    if X_RANGE[0] <= x <= X_RANGE[1] and Y_RANGE[0] <= y <= Y_RANGE[1]:
        eligible.append((lid, x, y))
eligible.sort()  # deterministic regardless of file order
if len(eligible) < 2:
    sys.exit("no eligible links found in the study area")
print(f"{len(eligible)} eligible links of {len(links)} '{LINK_MODE}' links")

rng = random.Random(SEED)  # own instance: independent of global state


def end(link):
    return {"x": link[1], "y": link[2]}


pairs = []
for i in range(N):
    o, d = rng.sample(eligible, 2)  # origin != destination
    dep_ns = rng.randint(*DEP_RANGE_S) * NS
    pairs.append({
        "person_id": f"p{i}",
        "from_link_id": o[0],
        "from": end(o),
        "to_link_id": d[0],
        "to": end(d),
        "mode": "pt",
        "departure_time_ns": dep_ns,
        "now_ns": dep_ns,
    })

with open(OUT, "w") as f:
    json.dump(pairs, f)
print(f"wrote {N} pairs (seed {SEED}) to {OUT}")
