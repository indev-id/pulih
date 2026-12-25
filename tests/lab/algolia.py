"""A small stand-in for Algolia, for services.sh. It knows only what Pulih uses, as the API
reference describes it: https://www.algolia.com/doc/rest-api/search/

Tasks are published on the second look, so that waiting is tested. GET /lab/summary describes
everything, to compare before and after.
"""

import hashlib
import json
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

APP, KEY = "LAB123", "secret-key"
indices = {}  # name: {"records": {id: record}, "settings": {}, "synonyms": {}, "rules": {}}
tasks = {}
next_task = [1]


def new_index():
    return {"records": {}, "settings": {}, "synonyms": {}, "rules": {}}


def task():
    number = next_task[0]
    next_task[0] += 1
    tasks[number] = 0
    return {"taskID": number, "updatedAt": "2026-01-01T00:00:00Z"}


def records(name):
    """A standard replica shows the records of its primary."""
    index = indices[name]
    primary = index["settings"].get("primary")
    return indices[primary]["records"] if primary in indices else index["records"]


def seed():
    shop = new_index()
    for i in range(2500):
        shop["records"][str(i)] = {"objectID": str(i), "name": f"Ü {i}\nx", "price": i / 3, "tags": ["a", {"b": None}]}
    shop["settings"] = {"searchableAttributes": ["name"], "customRanking": ["desc(price)"], "replicas": ["shop_cheap", "virtual(shop_new)"]}
    for i in range(1500):
        shop["synonyms"][f"s{i}"] = {"objectID": f"s{i}", "type": "synonym", "synonyms": ["sea", f"ocean{i}"]}
    shop["rules"]["r1"] = {"objectID": "r1", "conditions": [{"pattern": "cheap", "anchoring": "contains"}], "consequence": {"params": {"filters": "price < 10"}}}
    indices["shop"] = shop
    cheap = new_index()
    cheap["settings"] = {"primary": "shop", "ranking": ["asc(price)", "typo"]}
    cheap["synonyms"]["own"] = {"objectID": "own", "type": "oneWaySynonym", "input": "a", "synonyms": ["b"]}
    indices["shop_cheap"] = cheap
    virtual = new_index()
    virtual["settings"] = {"primary": "shop", "customRanking": ["desc(name)"]}
    indices["shop_new"] = virtual
    blog = new_index()
    blog["records"]["a/b"] = {"objectID": "a/b", "text": "x"}
    indices["blog"] = blog


def summary():
    out = {}
    for name in sorted(indices):
        index = indices[name]
        rows = [index["settings"], records(name), index["synonyms"], index["rules"]]
        out[name] = [len(records(name))] + [hashlib.sha256(json.dumps(r, sort_keys=True).encode()).hexdigest()[:12] for r in rows]
    return out


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def answer(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        length = int(self.headers.get("content-length") or 0)
        return json.loads(self.rfile.read(length) or b"null")

    def handle_any(self, method):
        url = urlparse(self.path)
        path, query = url.path, parse_qs(url.query)
        if path == "/lab/summary":
            return self.answer(200, summary())
        if path.startswith("/lab/"):
            return self.lab(method, path[5:], self.body())
        if self.headers.get("x-algolia-application-id") != APP or self.headers.get("x-algolia-api-key") != KEY:
            return self.answer(403, {"message": "Invalid Application-ID or API key", "status": 403})
        if path == "/1/indexes" and method == "GET":
            page, per = int(query.get("page", ["0"])[0]), int(query.get("hitsPerPage", ["100"])[0])
            names = sorted(indices)
            items = [{"name": n, "entries": len(records(n)), **({"primary": indices[n]["settings"]["primary"]} if "primary" in indices[n]["settings"] else {})} for n in names[page * per:(page + 1) * per]]
            return self.answer(200, {"items": items, "nbPages": max(1, -(-len(names) // per))})
        if path.startswith("/1/keys/"):
            return self.answer(404, {"message": "Key does not exist", "status": 404})
        m = re.fullmatch(r"/1/indexes/([^/]+)(/.*)?", path)
        if not m:
            return self.answer(404, {"message": "Not found", "status": 404})
        name, rest = unquote(m.group(1)), m.group(2) or ""
        if (m2 := re.fullmatch(r"/task/(\d+)", rest)) and method == "GET":
            number = int(m2.group(1))
            tasks[number] += 1
            return self.answer(200, {"status": "published" if tasks[number] > 1 else "notPublished"})
        if method == "DELETE" and rest == "":
            removed = indices.pop(name, None)
            # Its replicas become indices of their own.
            for other in indices.values():
                if removed and other["settings"].get("primary") == name:
                    other["settings"].pop("primary")
            return self.answer(200 if removed else 404, task() if removed else {"message": "Index does not exist", "status": 404})
        if method == "PUT" and rest == "/settings":
            body = self.body()
            index = indices.setdefault(name, new_index())
            if "primary" in body:
                return self.answer(400, {"message": "primary is read-only", "status": 400})
            for replica in body.get("replicas", []):
                rname = re.sub(r"^virtual\((.*)\)$", r"\1", replica)
                indices.setdefault(rname, new_index())["settings"]["primary"] = name
            # Only what is given changes.
            index["settings"].update(body)
            return self.answer(200, task())
        if name not in indices:
            return self.answer(404, {"message": "Index does not exist", "status": 404})
        index = indices[name]
        if rest.startswith("/settings") and method == "GET":
            return self.answer(200, index["settings"])
        if rest in ("/synonyms/search", "/rules/search") and method == "POST":
            body = self.body()
            what = rest.split("/")[1]
            page, per = body.get("page", 0), body.get("hitsPerPage", 20)
            items = sorted(index[what].values(), key=lambda i: i["objectID"])
            hits = [{**i, "_highlightResult": {"x": 1}} for i in items[page * per:(page + 1) * per]]
            return self.answer(200, {"hits": hits, "nbHits": len(items), "page": page, "nbPages": -(-len(items) // per)})
        if rest == "/browse" and method == "POST":
            body = self.body()
            start = int(body.get("cursor", "0"))
            per = body.get("hitsPerPage", 1000)
            items = sorted(records(name).values(), key=lambda r: r["objectID"])
            page = items[start:start + per]
            result = {"hits": page, "nbHits": len(items)}
            if start + per < len(items):
                result["cursor"] = str(start + per)
            return self.answer(200, result)
        if rest in ("/synonyms/batch", "/rules/batch") and method == "POST":
            what = rest.split("/")[1]
            if query.get("replaceExistingSynonyms") == ["true"] or query.get("clearExistingRules") == ["true"]:
                index[what] = {}
            for item in self.body():
                index[what][item["objectID"]] = item
            return self.answer(200, task())
        if rest == "/batch" and method == "POST":
            for request in self.body()["requests"]:
                assert request["action"] == "updateObject", request
                index["records"][request["body"]["objectID"]] = request["body"]
            return self.answer(200, {**task(), "objectIDs": []})
        if rest == "/operation" and method == "POST":
            body = self.body()
            assert body["operation"] == "move", body
            target = body["destination"]
            replicas = indices.get(target, {}).get("settings", {}).get("replicas")
            indices[target] = indices.pop(name)
            if replicas:
                indices[target]["settings"]["replicas"] = replicas
            return self.answer(200, task())
        return self.answer(404, {"message": f"not in the lab: {method} {path}", "status": 404})

    def lab(self, method, what, body):
        """Changes for the test, without the API."""
        if what == "delete-record":
            del indices[body["index"]]["records"][body["id"]]
        elif what == "delete-index":
            indices.pop(body["index"])
        elif what == "change-synonym":
            indices[body["index"]]["synonyms"]["s1"]["synonyms"] = ["changed"]
        return self.answer(200, summary())

    def do_GET(self):
        self.handle_any("GET")

    def do_POST(self):
        self.handle_any("POST")

    def do_PUT(self):
        self.handle_any("PUT")

    def do_DELETE(self):
        self.handle_any("DELETE")


if __name__ == "__main__":
    seed()
    ThreadingHTTPServer(("0.0.0.0", 8000), Handler).serve_forever()
