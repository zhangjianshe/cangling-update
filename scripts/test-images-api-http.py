#!/usr/bin/env python3
"""Run the image API on a master and a worker with isolated fake K3s runtimes."""
import datetime
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener
import uuid


EXPORT = "/api/v1/images/export"
DISTRIBUTE = "/api/v1/images/distribute"
IMAGES = ["registry.example/broker:1.4.0", "registry.example/map:2.3.1"]
ARCH = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]
OTHER_ARCH = "arm64" if ARCH == "amd64" else "amd64"
OPENER = build_opener(ProxyHandler({}))
FAKE_K3S = r'''#!/usr/bin/env python3
import hashlib
import io
import json
import os
from pathlib import Path
import sys
import tarfile
import time

state = Path(os.environ["IMAGE_TEST_RUNTIME"])
args = sys.argv[1:]
legacy_import = args[:3] == ["ctr", "images", "import"]
if legacy_import:
    arch = {"x86_64": "amd64", "aarch64": "arm64"}[os.uname().machine]
    args = ["ctr", "-n", "k8s.io", "images", "import", "--platform", "linux/" + arch, args[3]]

def bundle(refs, platforms):
    files = {}
    def blob(value):
        data = json.dumps(value).encode()
        digest = hashlib.sha256(data).hexdigest()
        files["blobs/sha256/" + digest] = data
        return {"digest": "sha256:" + digest, "size": len(data)}

    manifests = []
    for ref in refs:
        children = []
        for platform in platforms:
            if ref.endswith(":incomplete") and platform == "linux/arm64":
                continue
            os_name, arch = platform.split("/")
            config = blob({"os": os_name, "architecture": arch, "image": ref})
            child = blob({"config": config, "layers": []})
            child["platform"] = {"os": os_name, "architecture": arch}
            children.append(child)
        descriptor = blob({"manifests": children})
        descriptor["annotations"] = {"io.containerd.image.name": ref}
        manifests.append(descriptor)

    files["index.json"] = json.dumps({"manifests": manifests}).encode()
    files["oci-layout"] = b'{"imageLayoutVersion":"1.0.0"}'
    return files

def export(path, refs, platforms):
    # ctr keeps the original multi-platform index even for a single-platform export.
    files = bundle(refs, ["linux/amd64", "linux/arm64"])
    for image in json.loads(files["index.json"])["manifests"]:
        for child in json.loads(files["blobs/" + image["digest"].replace(":", "/")])["manifests"]:
            p = child["platform"]
            if p["os"] + "/" + p["architecture"] not in platforms:
                leaf = json.loads(files.pop("blobs/" + child["digest"].replace(":", "/")))
                files.pop("blobs/" + leaf["config"]["digest"].replace(":", "/"))
    time.sleep(0.6)
    with tarfile.open(path, "w") as tar:
        for name, data in files.items():
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            tar.addfile(entry, io.BytesIO(data))

source_file = state.with_suffix(".source.json")
native = "linux/" + {"x86_64": "amd64", "aarch64": "arm64"}[os.uname().machine]
sources = json.loads(source_file.read_text()) if source_file.exists() else {
    "registry.example/broker:1.4.0": [native], "registry.example/map:2.3.1": [native],
}

def local_content():
    files = {}
    roots = {}
    for ref, platforms in sources.items():
        current = bundle([ref], ["linux/amd64", "linux/arm64"])
        root = json.loads(current["index.json"])["manifests"][0]["digest"]
        roots[ref] = root
        manifests = json.loads(current["blobs/" + root.replace(":", "/")])["manifests"]
        for child in manifests:
            p = child["platform"]
            if p["os"] + "/" + p["architecture"] not in platforms:
                leaf_name = "blobs/" + child["digest"].replace(":", "/")
                leaf = json.loads(current.pop(leaf_name))
                current.pop("blobs/" + leaf["config"]["digest"].replace(":", "/"))
        files.update(current)
    return roots, files

if args[:4] == ["ctr", "-n", "k8s.io", "content"]:
    roots, files = local_content()
    if args[4] == "list":
        print("\n".join(name.replace("blobs/sha256/", "sha256:") for name in files if name.startswith("blobs/")))
    elif args[4] == "get":
        sys.stdout.buffer.write(files["blobs/" + args[5].replace(":", "/")])
    else:
        sys.exit(2)
    sys.exit(0)

pin = "io.cri-containerd.pinned=pinned"
if args[:4] == ["ctr", "-n", "k8s.io", "images"] and args[4] in ("list", "check", "label"):
    roots, files = local_content()
    runtime = json.loads(state.read_text()) if state.exists() else {"images": []}
    by_name = {row["repoTags"][0]: row for row in runtime["images"]}
    if args[4] == "label":
        assert args[6:] == [pin], args
        if (state.parent / "fail-pin").exists():
            sys.exit(1)
        by_name[args[5]]["pinned"] = True
        state.write_text(json.dumps(runtime))
        print("io.cri-containerd.image=managed," + pin)
        sys.exit(0)
    if args[4] == "list":
        print("REF TYPE DIGEST SIZE PLATFORMS LABELS")
        for ref, row in by_name.items():
            roots[ref] = row["target"]
        for ref, digest in roots.items():
            labels = pin if by_name.get(ref, {}).get("pinned") else "-"
            print(ref, "application/vnd.oci.image.index.v1+json", digest, "1 KiB", native, labels)
    else:
        print("REF TYPE DIGEST STATUS SIZE UNPACKED")
        for arg in args[5:]:
            assert arg.startswith("name=="), arg
            ref = json.loads(arg[6:])
            if ref in by_name:
                row = by_name[ref]
                status = "incomplete" if row.get("incomplete") else "complete"
                print(ref, "application/vnd.oci.image.index.v1+json", row["target"], status, "(2/2) 1 KiB/1 KiB true")
    sys.exit(0)

if args[:5] == ["ctr", "-n", "k8s.io", "images", "pull"]:
    failure = state.parent / "fail-next-pull"
    if failure.exists():
        failure.unlink()
        sys.exit(7)
    ref = args[-1]
    if "@sha256:" in ref:
        roots, files = local_content()
        pinned = ref.split("@", 1)[1]
        ref = next(name for name, digest in roots.items() if digest == pinned)
    requested = args[args.index("--platform") + 1]
    platforms = sources.setdefault(ref, [])
    if requested not in platforms:
        platforms.append(requested)
    source_file.write_text(json.dumps(sources))
    with state.with_suffix(".pulls").open("a") as pulls:
        pulls.write(ref + " " + requested + "\n")
    sys.exit(0)

if args[:3] == ["crictl", "images", "--output"]:
    (state.parent / "crictl-called").touch()
    print(state.read_text() if state.exists() else '{"images":[]}')
elif args[:4] == ["ctr", "-n", "k8s.io", "images"]:
    operation, *params = args[4:]
    platforms = []
    while params[:1] == ["--platform"]:
        platforms.append(params[1])
        params = params[2:]
    path = params[0]
    stage = os.environ.get("IMAGE_TEST_WORKER_STAGING")
    if stage and not legacy_import:
        assert Path(path).parent == Path(stage), path
    if operation == "export":
        export(path, params[1:], platforms)
    elif operation == "import":
        with state.with_suffix(".imports").open("a") as log:
            log.write(path + "\n")
        if (state.parent / "fail-import").exists():
            sys.exit(9)
        failure = state.parent / "fail-next-import"
        if failure.exists():
            failure.unlink()
            sys.exit(9)
        pause = state.parent / "pause-import"
        if legacy_import:
            (state.parent / "legacy-import-started").touch()
        elif pause.exists():
            (state.parent / "api-import-started").touch()
            until = time.monotonic() + 15
            while pause.exists() and time.monotonic() < until:
                time.sleep(0.05)
            assert not pause.exists(), "test did not release paused import"
        time.sleep(0.8)
        archive = tarfile.open(fileobj=io.BytesIO(sys.stdin.buffer.read())) if path == "-" else tarfile.open(path)
        with archive as tar:
            def read(name):
                return json.load(tar.extractfile(name))
            def read_blob(desc):
                return read("blobs/" + desc["digest"].replace(":", "/"))
            result = []
            for image in read("index.json")["manifests"]:
                for manifest in read_blob(image)["manifests"]:
                    p = manifest["platform"]
                    if f"{p['os']}/{p['architecture']}" in platforms:
                        ref = image["annotations"]["io.containerd.image.name"]
                        result.append({"id": read_blob(manifest)["config"]["digest"], "repoTags": [ref],
                                       "target": image["digest"]})
                        break
            missing = state.parent / "omit-once"
            if missing.exists():
                missing.unlink()
                result.pop()
            state.write_text(json.dumps({"images": result}))
    else:
        sys.exit(2)
else:
    sys.exit(2)
'''


def free_port(family=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, family) as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def eventually(check, timeout=15):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        try:
            result = check()
            if result:
                return result
        except (OSError, sqlite3.OperationalError):
            pass
        time.sleep(0.1)
    raise AssertionError("Timed out waiting for API or node")


def request(base, path, data=None, key=None, token=None, method=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if key:
        headers["Idempotency-Key"] = key
    req = Request(base + path, data=None if data is None else json.dumps(data).encode(), headers=headers, method=method)
    try:
        with OPENER.open(req, timeout=10) as response:
            return response.status, json.load(response)
    except HTTPError as error:
        return error.code, json.load(error)


def add_node(db, node_id, address, arch, online):
    now = datetime.datetime.now(datetime.timezone.utc)
    last_seen = now if online else now - datetime.timedelta(minutes=5)
    with sqlite3.connect(db) as conn:
        conn.execute(
            """INSERT INTO cluster_nodes (id,name,addr,role,info_json,registered_at,last_seen)
               VALUES (?,?,?,'worker',?,?,?)""",
            (node_id, node_id, address, json.dumps({"cpu": {"arch": arch}}),
             now.isoformat(), last_seen.isoformat()),
        )


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/cangling-update").resolve()
    with tempfile.TemporaryDirectory(prefix="images-api-http-") as directory:
        root = Path(directory)
        bin_dir = root / "bin"
        bin_dir.mkdir()
        k3s = bin_dir / "k3s"
        k3s.write_text(FAKE_K3S)
        k3s.chmod(0o755)
        ip = bin_dir / "ip"
        ip.write_text("#!/usr/bin/env python3\nimport os\nprint('1.1.1.1 dev lo src ' + os.environ.get('IMAGE_TEST_IP', '127.0.0.1'))\n")
        ip.chmod(0o755)
        api_token, cluster_token = "", uuid.uuid4().hex
        exports = root / "exports"
        exports.mkdir()
        bundle = root / "master" / "watch" / "images.tar"
        env = dict(
            os.environ,
            PATH=f"{bin_dir}:{os.environ['PATH']}",
            CANGLING_CLUSTER_TOKEN=cluster_token,
            TOKIO_WORKER_THREADS="2",
        )
        processes = []
        logs = []

        def start(role, port, master=None, directory_name=None):
            node_name = directory_name or role
            node_ip = {"master": "127.0.0.10", "worker": "127.0.0.11", "late-worker": "127.0.0.12"}[node_name]
            node = root / node_name
            node.mkdir(exist_ok=True)
            executable = node / "cangling-update"
            if not executable.exists():
                shutil.copy2(binary, executable)
            log_path = node / "http.log"
            logs.append(log_path)
            args = [str(executable), "--role", role, "--bind", node_ip,
                    "--port", str(port), "--discovery-port", str(free_port(socket.SOCK_DGRAM)),
                    "--data-dir", str(node / "config"), "--images-dir", str(node / "watch")]
            if master:
                args.extend(("--master", master))
            with log_path.open("ab") as log:
                proc = subprocess.Popen(
                    args, stdout=log, stderr=log,
                    env=dict(
                        env,
                        IMAGE_TEST_RUNTIME=str(node / "runtime.json"),
                        IMAGE_TEST_IP=node_ip,
                        IMAGE_TEST_WORKER_STAGING=str(node / "watch" / ".image-api-staging") if role == "worker" else "",
                    ),
                )
            processes.append(proc)
            base_url = f"http://{node_ip}:{port}"
            eventually(lambda: request(base_url, "/api/auth/status")[0] == 200)
            return proc, base_url

        def poll(job):
            def check():
                status, body = request(base, job["status_url"], token=api_token)
                assert status == 200 and body["job_id"] == job["job_id"], (status, body)
                if body["status"] in ("succeeded", "partial_success", "failed"):
                    return body
            return eventually(check, timeout=40)

        def submit(path, body, key):
            return request(base, path, body, key, api_token)

        def accepted(path, body, key):
            status, job = submit(path, body, key)
            assert status == 202 and job["tar_path"] == body["tar_path"], (status, job)
            return job

        try:
            master_port = free_port()
            master, base = start("master", master_port)
            worker_port = free_port()
            start("worker", worker_port, base)
            database = root / "master" / "config" / "cangling.db"
            legacy_token = subprocess.check_output(
                [str(root / "master" / "cangling-update"), "--data-dir",
                 str(root / "master" / "config"), "issue-session", "--username", "admin"],
                text=True, env=env,
            ).split("token=")[1].strip()
            token_url = "/api/images/integration-token"
            assert request(base, token_url, {})[0] == 401
            assert request(base, token_url, token=legacy_token)[1] == {"configured": False}
            status, issued = request(base, token_url, {}, token=legacy_token)
            assert status == 200 and issued["token"].startswith("cui_"), status
            api_token = issued["token"]
            assert request(base, token_url, token=legacy_token)[1] == {"configured": True}
            assert request(base, token_url, token=api_token)[0] == 401
            with sqlite3.connect(database) as conn:
                stored = conn.execute("SELECT value FROM cluster_settings WHERE key=?",
                                      ("image_api_token_sha256",)).fetchone()[0]
                assert stored == hashlib.sha256(api_token.encode()).hexdigest()
                assert stored != api_token
            worker_id = (root / "worker" / "config" / "node-id").read_text().strip()
            master_id = (root / "master" / "config" / "node-id").read_text().strip()

            def worker_ready():
                with sqlite3.connect(database) as conn:
                    found = conn.execute("SELECT 1 FROM cluster_nodes WHERE id=?", (worker_id,)).fetchone()
                    if found:
                        conn.execute("UPDATE cluster_nodes SET addr=? WHERE id=?",
                                     (f"127.0.0.11:{worker_port}", worker_id))
                    return found
            eventually(worker_ready)
            offline_id = str(uuid.uuid4())
            add_node(database, offline_id, "127.0.0.2:5400", ARCH, False)
            add_node(database, "other-arch", "127.0.0.3:5400", OTHER_ARCH, True)

            export = {"source_node_id": worker_id, "images": IMAGES, "tar_path": str(bundle)}
            distribute = {"tar_path": str(bundle), "targets": {"mode": "all"}}

            assert request(base, EXPORT, export, "export-1")[0] == 401
            assert request(base, EXPORT, export, token=api_token)[0] == 400
            assert submit(DISTRIBUTE, {**distribute, "tar_path": str(exports / "missing.tar")}, "missing")[0] == 404
            assert submit(EXPORT, {**export, "tar_path": "relative.tar"}, "relative")[0] == 400

            export_job = accepted(EXPORT, export, "export-1")
            assert accepted(EXPORT, export, "export-1")["job_id"] == export_job["job_id"]
            status, error = submit(DISTRIBUTE, distribute, "all")
            assert status == 409 and error["error"]["code"] == "TAR_NOT_READY", (status, error)
            status, error = submit(EXPORT, {**export, "images": IMAGES[:1]}, "export-1")
            assert status == 409 and error["error"]["code"] == "IDEMPOTENCY_CONFLICT", (status, error)
            exported = poll(export_job)
            assert exported["status"] == "succeeded", exported
            assert exported["result"]["platforms"] == [f"linux/{ARCH}"]
            with bundle.open("rb") as archive:
                assert exported["result"]["sha256"] == hashlib.file_digest(archive, "sha256").hexdigest()
            assert exported["result"]["image_count"] == len(IMAGES)
            # The monitor requires two polls to auto-deploy an ordinary new file.
            time.sleep(6.5)
            assert not (root / "master" / "runtime.json").exists(), "API export triggered automatic import"
            status, error = submit(EXPORT, export, "export-other-key")
            assert status == 409 and error["error"]["code"] == "TAR_ALREADY_EXISTS", (status, error)
            assert request(base, export_job["status_url"])[0] == 401
            assert request(base, f"/api/v1/jobs/{uuid.uuid4()}", token=api_token)[0] == 404

            assert not (root / "worker" / "runtime.pulls").exists(), "local images contacted the registry"
            missing_ref = "registry.example/new:1.0"
            missing_request = {"images": [missing_ref, missing_ref],
                               "platforms": ["linux/amd64", "linux/arm64"],
                               "tar_path": str(exports / "pulled.tar")}
            pulled = accepted(EXPORT, missing_request, "pull-missing")
            assert poll(pulled)["status"] == "succeeded"
            replay_status, replay = submit(EXPORT, missing_request, "pull-missing")
            assert replay_status == 200 and replay["job_id"] == pulled["job_id"], (replay_status, replay)
            pulls = (root / "master" / "runtime.pulls").read_text().splitlines()
            assert sorted(pulls) == [missing_ref + " linux/amd64", missing_ref + " linux/arm64"], pulls

            (root / "master" / "fail-next-pull").touch()
            registry_failure = {"images": ["registry.example/retry:1.0"],
                                "platforms": [f"linux/{ARCH}"],
                                "tar_path": str(exports / "registry-retry.tar")}
            failed_pull = poll(accepted(EXPORT, registry_failure, "registry-fails-once"))
            assert failed_pull["status"] == "failed", failed_pull
            assert not Path(registry_failure["tar_path"]).exists()
            recovered_pull = poll(accepted(EXPORT, registry_failure, "registry-retry"))
            assert recovered_pull["status"] == "succeeded", recovered_pull

            distributed = poll(accepted(DISTRIBUTE, distribute, "all"))
            assert distributed["status"] == "partial_success", distributed
            nodes = {node["node_id"]: node for node in distributed["nodes"]}
            assert nodes[worker_id]["status"] == nodes[master_id]["status"] == "imported", nodes
            assert nodes[worker_id]["received_bytes"] == nodes[worker_id]["total_bytes"] == bundle.stat().st_size
            assert nodes[offline_id]["error"]["code"] == "NODE_OFFLINE", nodes
            assert nodes["other-arch"]["error"]["code"] == "INCOMPATIBLE_PLATFORM", nodes
            for role in ("master", "worker"):
                installed = json.loads((root / role / "runtime.json").read_text())
                assert {row["repoTags"][0] for row in installed["images"]} == set(IMAGES)
                assert all(row.get("pinned") for row in installed["images"]), installed
                assert not (root / role / "crictl-called").exists()

            late_config = root / "late-worker" / "config"
            late_config.mkdir(parents=True)
            (late_config / "node-id").write_text(offline_id)
            late_port = free_port()
            start("worker", late_port, base, directory_name="late-worker")
            def late_ready():
                with sqlite3.connect(database) as conn:
                    row = conn.execute("SELECT last_seen FROM cluster_nodes WHERE id=?", (offline_id,)).fetchone()
                    online = row and datetime.datetime.fromisoformat(row[0]) > datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(seconds=30)
                    if online:
                        conn.execute("UPDATE cluster_nodes SET addr=? WHERE id=?", (f"127.0.0.12:{late_port}", offline_id))
                    return online
            eventually(late_ready)
            caught_up = poll(accepted(DISTRIBUTE, {**distribute,
                "targets": {"mode": "selected", "node_ids": [offline_id]}}, "offline-catch-up"))
            assert caught_up["status"] == "succeeded" and caught_up["nodes"][0]["status"] == "imported", caught_up

            selected = {**distribute, "targets": {"mode": "selected", "node_ids": [worker_id]}}
            worker = root / "worker"
            runtime = worker / "runtime.json"
            imports = worker / "runtime.imports"
            before = imports.read_text()
            data = json.loads(runtime.read_text())
            data["images"][0]["pinned"] = False
            runtime.write_text(json.dumps(data))
            (worker / "fail-pin").touch()
            warning = poll(accepted(DISTRIBUTE, selected, "pin-warning"))
            assert warning["status"] == "succeeded" and "防回收" in warning["nodes"][0]["warning"], warning
            (worker / "fail-pin").unlink()
            repeated = poll(accepted(DISTRIBUTE, selected, "selected"))
            assert repeated["status"] == "succeeded" and repeated["nodes"][0]["status"] == "already_present"

            assert not repeated["nodes"][0].get("warning"), repeated
            assert imports.read_text() == before and json.loads(runtime.read_text())["images"][0]["pinned"]
            for field, value in [("target", "sha256:" + "f" * 64), ("incomplete", True)]:
                data = json.loads(runtime.read_text())
                data["images"][0][field] = value
                runtime.write_text(json.dumps(data))
                repaired = poll(accepted(DISTRIBUTE, selected, "repair-" + field))
                assert repaired["nodes"][0]["status"] == "imported", repaired
                assert all(row["pinned"] for row in json.loads(runtime.read_text())["images"])

            mixed_path = exports / "mixed.tar"
            mixed = {"tar_path": str(mixed_path), "images": IMAGES, "platforms": ["linux/arm64", "linux/amd64"]}
            assert poll(accepted(EXPORT, mixed, "mixed"))["result"]["platforms"] == ["linux/amd64", "linux/arm64"]
            incomplete = {**mixed, "tar_path": str(exports / "incomplete.tar"),
                          "images": ["registry.example/broker:incomplete"]}
            failed = poll(accepted(EXPORT, incomplete, "incomplete"))
            assert failed["status"] == "failed" and failed["error"]["code"] == "EXPORT_FAILED", failed
            assert not Path(incomplete["tar_path"]).exists()

            (root / "worker" / "fail-next-import").touch()
            retry_body = {"tar_path": str(exports / "pulled.tar"),
                          "targets": {"mode": "selected", "node_ids": [worker_id]}}
            recovered = poll(accepted(DISTRIBUTE, retry_body, "fail-once"))
            assert recovered["nodes"][0]["status"] == "imported", recovered
            assert imports.read_text().splitlines()[-1] == imports.read_text().splitlines()[-2]
            (worker / "fail-import").touch()
            rejected = poll(accepted(DISTRIBUTE, selected, "persistent-failure"))
            assert rejected["status"] == "failed" and rejected["nodes"][0]["status"] == "failed", rejected
            (worker / "fail-import").unlink()
            (worker / "omit-once").touch()
            retried = poll(accepted(DISTRIBUTE, selected, "incomplete-first-import"))
            assert retried["status"] == "succeeded" and retried["nodes"][0]["status"] == "imported", retried
            assert imports.read_text().splitlines()[-1] == imports.read_text().splitlines()[-2]
            assert not (worker / "crictl-called").exists()
            assert not (worker / "runtime.pulls").exists()

            assert request(base, "/api/images", token=api_token)[0] == 401
            assert request(base, "/api/images", token=legacy_token)[0] == 200
            with sqlite3.connect(database) as conn:
                conn.execute("UPDATE cluster_nodes SET addr=? WHERE id=?",
                             (f"127.0.0.10:{master_port}", master_id))
            legacy_directory = root / "legacy-packages"
            legacy_directory.mkdir()
            (legacy_directory / "legacy.tar").write_bytes(bundle.read_bytes())
            (legacy_directory / "legacy.tar.gz").write_bytes(gzip.compress(bundle.read_bytes()))

            def submit_legacy(filename, node_ids):
                status, job = request(base, "/api/images/import", {
                    "directory": str(legacy_directory), "filename": filename, "node_ids": node_ids,
                }, token=legacy_token)
                assert status == 200, (status, job)
                return job["job_id"]

            def poll_legacy(job_id):
                def check():
                    status, progress = request(base, f"/api/jobs/{job_id}", token=legacy_token)
                    assert status == 200, (status, progress)
                    if progress["done"]:
                        assert progress["error"] is None, progress
                        return progress
                return eventually(check)

            for filename in ("legacy.tar", "legacy.tar.gz"):
                poll_legacy(submit_legacy(filename, [master_id, worker_id]))
                assert (root / "worker" / "watch" / filename).is_file()

            another_bundle = exports / "concurrent.tar"
            concurrent_export = accepted(EXPORT, {
                "images": ["registry.example/broker:1.4.1"], "tar_path": str(another_bundle)
            }, "concurrent-export")
            assert poll(concurrent_export)["status"] == "succeeded"
            worker = root / "worker"
            legacy_started = worker / "legacy-import-started"
            legacy_started.unlink()
            pause = worker / "pause-import"
            pause.touch()
            try:
                remote_job = accepted(DISTRIBUTE, {
                    "tar_path": str(another_bundle),
                    "targets": {"mode": "selected", "node_ids": [worker_id]},
                }, "concurrent-distribute")
                eventually((worker / "api-import-started").is_file)
                poll_legacy(submit_legacy("legacy.tar", [master_id]))
                assert request(base, remote_job["status_url"], token=api_token)[1]["status"] == "running"

                (legacy_directory / "same-node.tar").write_bytes(bundle.read_bytes())
                same_node_job = submit_legacy("same-node.tar", [worker_id])
                eventually((worker / "watch" / "same-node.tar").is_file)
                assert not legacy_started.exists(), "legacy K3s import overlapped another write on this node"
            finally:
                pause.unlink(missing_ok=True)
            assert poll(remote_job)["status"] == "succeeded"
            poll_legacy(same_node_job)
            assert legacy_started.exists()
            assert not list((worker / "watch" / ".image-api-staging").iterdir())

            invalid_id = str(uuid.uuid4())
            with sqlite3.connect(database) as conn:
                conn.execute(
                    """INSERT INTO image_api_jobs (id,operation,request_key,fingerprint,tar_path,active,data)
                       VALUES (?,'export','broken-record','fixture',?,1,?)""",
                    (invalid_id, str(exports / "broken.tar"), '{"incomplete":'),
                )
            interrupted_path = exports / "interrupted.tar"
            interrupted = accepted(EXPORT, {**export, "tar_path": str(interrupted_path)}, "interrupted")
            master.terminate()
            master.wait(timeout=10)
            restarted, base = start("master", master_port)
            status, replay = submit(EXPORT, export, "export-1")
            assert status == 200 and replay["job_id"] == export_job["job_id"], (status, replay)
            assert poll(distributed)["nodes"] == distributed["nodes"]
            status, recovered = request(base, f"/api/v1/jobs/{invalid_id}", token=api_token)
            assert status == 200 and recovered["status"] == "failed", (status, recovered)
            assert recovered["error"]["code"] == "JOB_RECOVERY_FAILED", recovered
            interrupted_job = poll(interrupted)
            assert interrupted_job["status"] == "failed" and interrupted_job["error"]["code"] == "JOB_INTERRUPTED"
            assert not interrupted_path.exists()
            assert request(base, "/api/images", token=legacy_token)[0] == 200

            restarted.terminate()
            restarted.wait(timeout=10)
            with sqlite3.connect(database) as conn:
                conn.execute("ALTER TABLE image_api_jobs RENAME COLUMN data TO unreadable_data")
            _, base = start("master", master_port)
            assert "启动时无法恢复镜像 API 任务" in (root / "master" / "http.log").read_text()
            assert request(base, "/api/images", token=legacy_token)[0] == 200
            status, replacement = request(base, token_url, {}, token=legacy_token)
            assert status == 200
            assert request(base, "/api/v1/images/nodes", token=api_token)[0] == 401
            api_token = replacement["token"]
            assert request(base, "/api/v1/images/nodes", token=api_token)[0] == 200
            assert request(base, token_url, token=legacy_token, method="DELETE")[0] == 200
            assert request(base, "/api/v1/images/nodes", token=api_token)[0] == 401
            assert request(base, token_url, token=legacy_token)[1] == {"configured": False}
            print("Image API: service-issued token scope/rotation/revocation, local reuse, pinned registry fallback, duplicate references, offline catch-up, failed-node retry, legacy TAR/gzip imports, concurrency, staging and restart recovery passed")
        except Exception:
            for path in set(logs):
                print(f"--- {path.parent.name} ---\n{path.read_text()}", file=sys.stderr)
            raise
        finally:
            for process in reversed(processes):
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=10)


if __name__ == "__main__":
    main()
