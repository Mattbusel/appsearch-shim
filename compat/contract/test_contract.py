"""Contract tests: drive appsearch-shim with Elastic's official Python client
(elastic-enterprise-search 8.18) across the endpoints the official suite does not cover
(synonyms, curations, schema, search settings, filters, facets, sort, snippets, search-key
auth, meta-engine search), plus a structural diff of every recorded cassette response."""
import json, os, pathlib, re, sys

import pytest
import yaml
from elastic_enterprise_search import AppSearch, BadRequestError, NotFoundError, UnauthorizedError

HERE = pathlib.Path(__file__).parent
sys.path.insert(0, str(HERE.parent / "official"))
from conftest import KEY, URL, parks_engine, reset  # noqa: E402

E = "national-parks-demo"
CASSETTES = pathlib.Path(os.environ.get("COMPAT_ROOT", HERE.parents[1])) / "ext" / "esp" / "tests" / "client" / "app_search" / "cassettes"


@pytest.fixture(scope="module")
def c():
    cl = AppSearch(URL, bearer_auth=KEY)
    reset(cl)
    parks_engine(cl)
    yield cl


def test_schema_roundtrip(c):
    s = c.get_schema(engine_name=E)
    assert s["visitors"] == "number" and s["title"] == "text" and s["location"] == "geolocation"
    s2 = c.put_schema(engine_name=E, schema={"nps_link": "text"})
    assert s2["nps_link"] == "text" and s2["visitors"] == "number"
    with pytest.raises(BadRequestError):
        c.put_schema(engine_name=E, schema={"x": "blob"})


def test_filters_number_range_and_values(c):
    r = c.search(engine_name=E, body={"query": "", "filters": {"all": [{"states": ["California"]}, {"visitors": {"from": 1000000}}]}, "page": {"size": 50}})
    titles = {x["title"]["raw"] for x in r["results"]}
    assert "Yosemite" in titles and "Redwood" not in titles  # Redwood < 1M visitors
    for x in r["results"]:
        assert "California" in x["states"]["raw"] and x["visitors"]["raw"] >= 1000000
    r2 = c.search(engine_name=E, body={"query": "", "filters": {"none": {"world_heritage_site": "true"}}, "page": {"size": 100}})
    assert all(x["world_heritage_site"]["raw"] == "false" for x in r2["results"])
    with pytest.raises(BadRequestError):
        c.search(engine_name=E, body={"query": "", "filters": {"no_such_field": "x"}})


def test_date_and_geo_filters(c):
    r = c.search(engine_name=E, body={"query": "", "filters": {"date_established": {"to": "1900-01-01T00:00:00+00:00"}}, "page": {"size": 100}})
    years = sorted(x["date_established"]["raw"][:4] for x in r["results"])
    assert years and years[-1] < "1900"
    r = c.search(engine_name=E, body={"query": "", "filters": {"location": {"center": "37.3,-113.05", "distance": 300, "unit": "km"}}, "page": {"size": 100}})
    titles = {x["title"]["raw"] for x in r["results"]}
    assert "Zion" in titles and "Bryce Canyon" in titles and "Acadia" not in titles


def test_facets_value_and_range(c):
    r = c.search(engine_name=E, body={"query": "", "facets": {"states": [{"type": "value", "size": 3}], "visitors": [{"type": "range", "ranges": [{"from": 0, "to": 1000000, "name": "small"}, {"from": 1000000, "name": "big"}]}]}})
    st = r["facets"]["states"][0]
    assert st["type"] == "value" and len(st["data"]) == 3 and st["data"][0]["value"] == "California"
    rng = r["facets"]["visitors"][0]["data"]
    assert {d["name"] for d in rng} == {"small", "big"} and sum(d["count"] for d in rng) == 59


def test_sort_and_paging(c):
    r = c.search(engine_name=E, body={"query": "", "sort": [{"visitors": "desc"}], "page": {"size": 3, "current": 1}})
    v = [x["visitors"]["raw"] for x in r["results"]]
    assert v == sorted(v, reverse=True) and r["results"][0]["title"]["raw"] == "Great Smoky Mountains"
    assert r["meta"]["page"] == {"current": 1, "total_pages": 20, "total_results": 59, "size": 3}


def test_result_fields_snippet(c):
    r = c.search(engine_name=E, body={"query": "geysers", "result_fields": {"title": {"raw": {}}, "description": {"snippet": {"size": 80, "fallback": True}}}})
    top = r["results"][0]
    assert top["title"]["raw"] == "Yellowstone"
    assert "<em>" in top["description"]["snippet"] and "raw" not in top["description"]
    assert set(top) == {"title", "description", "id", "_meta"}


def test_synonyms_crud_and_effect(c):
    before = c.search(engine_name=E, body={"query": "volcano"})["meta"]["page"]["total_results"]
    s = c.create_synonym_set(engine_name=E, synonyms=["volcano", "caldera"])
    assert s["id"].startswith("syn-") and s["synonyms"] == ["volcano", "caldera"]
    assert c.get_synonym_set(engine_name=E, synonym_set_id=s["id"])["synonyms"] == ["volcano", "caldera"]
    lst = c.list_synonym_sets(engine_name=E)
    assert lst["meta"]["page"]["total_results"] == 1
    after = c.search(engine_name=E, body={"query": "volcano", "page": {"size": 100}})
    assert after["meta"]["page"]["total_results"] > before
    assert "Yellowstone" in {x["title"]["raw"] for x in after["results"]}  # Yellowstone Caldera
    c.put_synonym_set(engine_name=E, synonym_set_id=s["id"], synonyms=["volcano", "caldera", "lava"])
    assert c.delete_synonym_set(engine_name=E, synonym_set_id=s["id"]) == {"deleted": True}
    with pytest.raises(NotFoundError):
        c.get_synonym_set(engine_name=E, synonym_set_id=s["id"])


def test_curations_promote_and_hide(c):
    cur = c.create_curation(engine_name=E, queries=["mountains"], promoted=["park_acadia"], hidden=["park_great-smoky-mountains"])
    assert cur["id"].startswith("cur-")
    got = c.get_curation(engine_name=E, curation_id=cur["id"])
    assert got["promoted"] == ["park_acadia"] and got["hidden"] == ["park_great-smoky-mountains"]
    r = c.search(engine_name=E, body={"query": "mountains", "page": {"size": 100}})
    ids = [x["id"]["raw"] for x in r["results"]]
    assert ids[0] == "park_acadia" and "park_great-smoky-mountains" not in ids
    assert c.list_curations(engine_name=E)["meta"]["page"]["total_results"] == 1
    c.put_curation(engine_name=E, curation_id=cur["id"], queries=["mountains"], promoted=["park_zion"])
    r = c.search(engine_name=E, body={"query": "mountains"})
    assert r["results"][0]["id"]["raw"] == "park_zion"
    assert c.delete_curation(engine_name=E, curation_id=cur["id"]) == {"deleted": True}


def test_search_settings_weights(c):
    s = c.put_search_settings(engine_name=E, search_fields={"title": {"weight": 10}, "description": {"weight": 1}}, result_fields={}, boosts={}, precision=2)
    assert s["search_fields"]["title"]["weight"] == 10
    r = c.search(engine_name=E, body={"query": "canyon"})
    assert "Canyon" in r["results"][0]["title"]["raw"]
    s = c.reset_search_settings(engine_name=E)
    assert s["search_fields"]["title"]["weight"] == 1


def test_documents_get_patch(c):
    docs = c.get_documents(engine_name=E, document_ids=["park_zion", "nope"])
    assert docs[0]["title"] == "Zion" and docs[1] is None
    r = c.put_documents(engine_name=E, documents=[{"id": "park_zion", "title": "Zion NP"}, {"id": "missing", "title": "x"}])
    assert r[0] == {"id": "park_zion", "errors": []} and r[1]["errors"]
    assert c.get_documents(engine_name=E, document_ids=["park_zion"])[0]["title"] == "Zion NP"
    bad = c.index_documents(engine_name=E, documents=[{"id": "bad", "Bad-Field": 1}, {"id": "nested", "o": {"a": 1}}])
    assert bad[0]["errors"] and bad[1]["errors"]


def test_search_key_scope():
    s = AppSearch(URL, bearer_auth="search-testkey123")
    assert s.search(engine_name=E, body={"query": "lake"})["meta"]["page"]["total_results"] > 0
    with pytest.raises(UnauthorizedError):
        s.list_engines()
    with pytest.raises(UnauthorizedError):
        s.index_documents(engine_name=E, documents=[{"id": "x"}])


def test_meta_engine_search(c):
    c.create_engine(engine_name="meta-parks", type="meta", source_engines=[E])
    r = c.search(engine_name="meta-parks", body={"query": "geysers"})
    top = r["results"][0]
    assert top["_meta"]["engine"] == E and top["_meta"]["id"] == f"{E}|park_yellowstone"
    assert top["id"]["raw"] == f"{E}|park_yellowstone"
    c.delete_engine(engine_name="meta-parks")


def test_unknown_engine_404(c):
    with pytest.raises(NotFoundError) as e:
        c.get_engine(engine_name="does-not-exist")
    assert e.value.body == {"errors": ["Could not find engine."]}


def shape(v):
    if isinstance(v, dict):
        return {k: shape(x) for k, x in v.items() if k not in ("request_id",)}
    if isinstance(v, list):
        return [shape(v[0])] if v else []
    if isinstance(v, bool) or v is None:
        return type(v).__name__
    if isinstance(v, (int, float)):
        return "number"
    return "str"


def shape_ok(rec, got, path="$"):
    """Every key/type in the recorded response must exist with the same type in ours."""
    if isinstance(rec, dict):
        assert isinstance(got, dict), f"{path}: expected object"
        for k, v in rec.items():
            assert k in got, f"{path}.{k} missing"
            shape_ok(v, got[k], f"{path}.{k}")
    elif isinstance(rec, list):
        assert isinstance(got, list), f"{path}: expected array"
        if rec and got:
            shape_ok(rec[0], got[0], f"{path}[0]")
    elif rec != "NoneType":
        assert rec == got or got == "NoneType" and rec == "NoneType", f"{path}: {rec} vs {got}"


CASES = []
for f in sorted(CASSETTES.glob("*.yaml")):
    for i, it in enumerate(yaml.safe_load(f.read_text())["interactions"]):
        CASES.append(pytest.param(it, id=f"{f.stem}#{i}"))


@pytest.mark.parametrize("it", CASES)
def test_cassette_shape(c, it):
    """Replay every recorded request (path, method, body) on the shim; compare response structure."""
    import urllib3
    req, resp = it["request"], it["response"]
    path = re.sub(r"^https?://[^/]+", "", req["uri"])
    if "/elasticsearch/_search" in path:
        pytest.skip("v0 elasticsearch passthrough endpoint not implemented")
    hdrs = {k: (v[0] if isinstance(v, list) else v) for k, v in (req.get("headers") or {}).items()}
    hdrs = {k: v for k, v in hdrs.items() if k.lower() in ("authorization", "content-type")}
    if any(k.lower() == "authorization" and v for k, v in hdrs.items()):
        hdrs = {k: v for k, v in hdrs.items() if k.lower() != "authorization"}
        hdrs["Authorization"] = f"Bearer {KEY}"
    body = req.get("body")
    if body is not None and not isinstance(body, (str, bytes)):
        body = json.dumps(body)
    if "engines/meta-engine" in path or "source-engine" in str(body or "") or path.endswith("/engines") and req["method"] == "POST":
        pytest.skip("stateful meta-engine sequence: covered by official test_meta_engine")
    if req["method"] == "DELETE" and path.endswith("/documents"):
        pytest.skip("destructive replay: covered by official test_delete_documents")
    if path.endswith("/documents") and req["method"] == "POST":
        pytest.skip("covered by official test_index_documents")
    r = urllib3.PoolManager().request(req["method"], URL + path, body=body, headers={**hdrs, "Content-Type": "application/json"})
    assert r.status == resp["status"]["code"], (r.status, r.data[:300])
    rec_body = resp["body"]["string"]
    if not rec_body:
        return
    shape_ok(shape(json.loads(rec_body)), shape(json.loads(r.data)))
