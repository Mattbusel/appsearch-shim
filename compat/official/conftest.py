"""Run Elastic's official App Search client tests (enterprise-search-python, Apache-2.0)
against appsearch-shim instead of Elastic Cloud. VCR is disabled (--disable-vcr) so every
request hits the shim live. Server state each cassette was recorded against is rebuilt
before each test."""
import json, os, pathlib, re
import pytest
from elastic_enterprise_search import AppSearch

URL = os.environ.get("SHIM_URL", "http://127.0.0.1:3002")
KEY = "private-ybzoyx7cok65hpxyxkwaarnn"  # the key the official tests are written with
ROOT = pathlib.Path(os.environ.get("COMPAT_ROOT", pathlib.Path(__file__).parents[2]))
PARKS = json.loads((ROOT / "data" / "parks.json").read_text())
SCHEMA = {"visitors": "number", "square_km": "number", "acres": "number",
          "date_established": "date", "location": "geolocation"}


def admin():
    return AppSearch(URL, bearer_auth=KEY)


def reset(c):
    for e in c.list_engines(page_size=100)["results"]:
        if e["type"] == "meta":
            c.delete_engine(engine_name=e["name"])
    for e in c.list_engines(page_size=100)["results"]:
        c.delete_engine(engine_name=e["name"])


def parks_engine(c):
    c.create_engine(engine_name="national-parks-demo")
    c.put_schema(engine_name="national-parks-demo", schema=SCHEMA)
    docs = []
    for p in PARKS:
        p = dict(p)
        p["date_established"] = re.sub(r"Z$", "+00:00", p["date_established"])
        p["world_heritage_site"] = str(p["world_heritage_site"]).lower()
        docs.append(p)
    for i in range(0, len(docs), 100):
        r = c.index_documents(engine_name="national-parks-demo", documents=docs[i:i + 100])
        assert all(not x["errors"] for x in r), r


@pytest.fixture()
def app_search():
    yield AppSearch(URL, bearer_auth=KEY)


@pytest.fixture(autouse=True)
def recorded_state(request):
    c = admin()
    reset(c)
    name = request.node.name
    if name in ("test_create_signed_search_key", "test_not_authorized", "test_meta_engine"):
        return
    parks_engine(c)
    if name == "test_list_engines":
        c.create_engine(engine_name="source-engine-1", language="en")
        c.create_engine(engine_name="source-engine-2")
