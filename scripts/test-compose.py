#!/usr/bin/env python3
"""Renders deploy/docker-compose*.yml the way Compose interpolates them and checks the web and caddy service facts. No Docker needed."""
import os
import re
import sys

import yaml

root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "deploy")
failures = 0


def check(name, cond):
    global failures
    if cond:
        print(f"ok   {name}")
    else:
        print(f"FAIL {name}", file=sys.stderr)
        failures += 1


def expand(s, env):
    """Compose interpolation: $$, ${V}, ${V:-d}, ${V-d}, ${V:+d}, ${V+d}, ${V:?m}, with nesting in the word."""
    out, i = [], 0
    while i < len(s):
        if s.startswith("$$", i):
            out.append("$")
            i += 2
        elif s.startswith("${", i):
            depth, j = 1, i + 2
            while depth:
                if s.startswith("${", j):
                    depth += 1
                    j += 2
                elif s[j] == "}":
                    depth -= 1
                    j += 1
                else:
                    j += 1
            body = s[i + 2 : j - 1]
            m = re.match(r"([A-Za-z_][A-Za-z0-9_]*)(?:(:?[-+?])(.*))?$", body, re.S)
            name, op, word = m.group(1), m.group(2), m.group(3)
            val = env.get(name)
            if op is None:
                out.append(val or "")
            else:
                colon = op.startswith(":")
                unset = val is None or (colon and val == "")
                kind = op[-1]
                if kind == "-":
                    out.append(expand(word, env) if unset else val)
                elif kind == "+":
                    out.append("" if unset else expand(word, env))
                else:
                    if unset:
                        raise ValueError(expand(word, env))
                    out.append(val)
            i = j
        else:
            out.append(s[i])
            i += 1
    return "".join(out)


def render(node, env):
    if isinstance(node, str):
        return expand(node, env)
    if isinstance(node, list):
        return [render(x, env) for x in node]
    if isinstance(node, dict):
        return {k: render(v, env) for k, v in node.items()}
    return node


def load(name, env):
    with open(os.path.join(root, name)) as f:
        return render(yaml.safe_load(f), env)


base = {
    "PYN_SERVER_VERSION": "v0.1.2",
    "PYN_WEB_VERSION": "v0.1.5",
    "POSTGRES_PASSWORD": "x",
    "PYN_SECRET_KEY": "y",
    "PYN_API_URL": "https://pyn.example.com",
}
old_env = dict(base, PYN_PUBLIC_URL="http://192.168.1.20:8080", PYN_WEB_PUBLISH="0.0.0.0:8080")
removed = re.compile(r"PYN_TLS_MODE|PYN_TLS=|PYN_TRUSTED_PROXY_RANGES|CF_API_TOKEN|CF_TOKEN|secrets:|sysctls|ip_unprivileged_port_start")

for name, plain in (("docker-compose.yml", {"db", "tls-init", "server", "web"}), ("docker-compose.web.yml", {"tls-init", "web"})):
    doc = load(name, base)
    svc = doc["services"]
    web = lambda env, name=name: load(name, env)["services"]["web"]
    text = open(os.path.join(root, name)).read()

    check(f"{name}: without the caddy profile the stack is exactly the plain one",
          {k for k, v in svc.items() if "profiles" not in v} == plain and "caddy" in svc)
    check(f"{name}: only the caddy service has a profile, and it is caddy", {k: v["profiles"] for k, v in svc.items() if "profiles" in v} == {"caddy": ["caddy"]})
    check(f"{name}: no service outside the profile publishes 80 or 443",
          not any(re.search(r":(80|443)(/udp)?$", p) for k, v in svc.items() if "profiles" not in v for p in v.get("ports", [])))

    w = web(old_env)
    upstream_tls = {"PYN_API_CA_FILE", "PYN_API_ALLOW_UNVERIFIED", "PYN_API_ALLOW_TLS12"} if name == "docker-compose.web.yml" else set()
    internal_tls = {"PYN_TLS_CERT_FILE", "PYN_TLS_KEY_FILE"} | ({"PYN_API_CA_FILE"} if name == "docker-compose.yml" else set())
    check(f"{name}: web is plain HTTP on 8080 and reads only its address, proxy and upstream TLS settings",
          set(w["environment"]) == {"PYN_API_URL", "PYN_BEHIND_PROXY"} | upstream_tls | internal_tls)
    behind = lambda extra, web=web: web(dict(base, **extra))["environment"]["PYN_BEHIND_PROXY"]
    check(f"{name}: forwarded headers are replaced without a proxy and kept with Caddy",
          behind({}) in ("", None) and behind({"PYN_SITE": "pyn.example.com"}) == "true")
    check(f"{name}: an explicit PYN_BEHIND_PROXY wins",
          behind({"PYN_BEHIND_PROXY": "true"}) == "true" and behind({"PYN_SITE": "pyn.example.com", "PYN_BEHIND_PROXY": "false"}) == "false")
    check(f"{name}: an existing .env keeps the 8080 mapping", w["ports"] == ["0.0.0.0:8080:8080"])
    check(f"{name}: default 8080 stays on loopback", web(base)["ports"] == ["127.0.0.1:8080:8080"])
    t = web(base)
    check(f"{name}: web is read-only with the nginx tmpfs entries, no capabilities and no new privileges",
          t["read_only"] is True and t["tmpfs"] == ["/tmp", "/etc/nginx/conf.d:uid=101,gid=101"] and t["cap_drop"] == ["ALL"]
          and "no-new-privileges:true" in t["security_opt"])
    check(f"{name}: web has no secrets or sysctls", not ({"secrets", "sysctls"} & set(t)))
    if upstream_tls:
        mount = {"type": "bind", "source": "/dev/null", "target": "/etc/pyn/api-ca.pem", "read_only": True, "bind": {"create_host_path": False}}
        check(f"{name}: unset upstream TLS settings reach the web app empty, with nothing mounted",
              all(not t["environment"][k] for k in upstream_tls) and t["volumes"] == [mount, "pyn-internal-tls:/run/pyn-tls:ro"])
        s = web(dict(base, PYN_API_CA_FILE="./ca.pem", PYN_API_ALLOW_UNVERIFIED="true", PYN_API_ALLOW_TLS12="true"))
        check(f"{name}: PYN_API_CA_FILE is mounted and named by its path in the container",
              s["volumes"] == [dict(mount, source="./ca.pem"), "pyn-internal-tls:/run/pyn-tls:ro"] and s["environment"]["PYN_API_CA_FILE"] == "/etc/pyn/api-ca.pem")
        check(f"{name}: the upstream opt-outs pass through",
              (s["environment"]["PYN_API_ALLOW_UNVERIFIED"], s["environment"]["PYN_API_ALLOW_TLS12"]) == ("true", "true"))
    else:
        check(f"{name}: web mounts only the internal CA, read-only", t.get("volumes") == ["pyn-internal-tls:/run/pyn-tls:ro"])
    check(f"{name}: no TLS setting remains in the file", not removed.search(text))
    check(f"{name}: the image is nginx's: the conf.d tmpfs is there", "/etc/nginx/conf.d" in text)

    c = load(name, base)["services"]["caddy"]
    check(f"{name}: caddy defaults to a pinned official image with a digest", re.fullmatch(r"caddy:2\.[0-9]+@sha256:[0-9a-f]{64}", c["image"]) is not None)
    check(f"{name}: PYN_CADDY_IMAGE overrides the image",
          load(name, dict(base, PYN_CADDY_IMAGE="registry.example/caddy-cf:2"))["services"]["caddy"]["image"] == "registry.example/caddy-cf:2")
    check(f"{name}: caddy publishes 80, 443 and 443/udp on all interfaces", c["ports"] == ["0.0.0.0:80:80", "0.0.0.0:443:443", "0.0.0.0:443:443/udp"])
    c2 = load(name, dict(base, PYN_WEB_PUBLISH_HTTP="127.0.0.1:8081", PYN_WEB_PUBLISH_TLS="10.0.0.5:8443"))["services"]["caddy"]
    check(f"{name}: PYN_WEB_PUBLISH_HTTP and _TLS override the host side", c2["ports"] == ["127.0.0.1:8081:80", "10.0.0.5:8443:443", "10.0.0.5:8443:443/udp"])
    check(f"{name}: every caddy port is well formed", all(re.fullmatch(r"[0-9.]+:[0-9]+:[0-9]+(/udp)?", p) for p in c["ports"]))
    check(f"{name}: caddy mounts the Caddyfile read-only and keeps /data and /config in named volumes",
          c["volumes"] == ["./Caddyfile:/etc/caddy/Caddyfile:ro", "pyn-internal-tls:/run/pyn-tls:ro", "caddy-data:/data", "caddy-config:/config"]
          and {"caddy-data", "caddy-config"} <= set(doc["volumes"]))
    check(f"{name}: caddy keeps NET_BIND_SERVICE for the binary's file capability", c["cap_drop"] == ["ALL"] and c["cap_add"] == ["NET_BIND_SERVICE"])
    check(f"{name}: caddy has no sysctls and no privileged mode", "sysctls" not in c and not c.get("privileged"))
    check(f"{name}: caddy restarts, rotates logs, waits for web and has a health check",
          c["restart"] == "unless-stopped" and c["logging"]["options"]["max-size"] == "10m" and c["depends_on"] == ["web"] and "healthcheck" in c)

full = "docker-compose.yml"
server = load(full, base)["services"]["server"]
def server_env(env, name=full):
    return load(name, env)["services"]["server"]["environment"]


check("no PYN_SITE and no PYN_PUBLIC_URL: the plain trial address", server["environment"]["PYN_PUBLIC_URL"] == "http://localhost:8080")
check("an existing .env keeps its explicit PYN_PUBLIC_URL", server_env(old_env)["PYN_PUBLIC_URL"] == "http://192.168.1.20:8080")
check("PYN_SITE alone derives the https address", server_env(dict(base, PYN_SITE="pyn.example.com"))["PYN_PUBLIC_URL"] == "https://pyn.example.com")
check("an IP address site derives the same way", server_env(dict(base, PYN_SITE="192.168.1.5"))["PYN_PUBLIC_URL"] == "https://192.168.1.5")
check("an explicit PYN_PUBLIC_URL wins over PYN_SITE",
      server_env(dict(base, PYN_SITE="pyn.example.com", PYN_PUBLIC_URL="https://other.example.com"))["PYN_PUBLIC_URL"] == "https://other.example.com")
check("an empty PYN_SITE and PYN_PUBLIC_URL fall back to the plain address", server_env(dict(base, PYN_SITE="", PYN_PUBLIC_URL=""))["PYN_PUBLIC_URL"] == "http://localhost:8080")
def proxies(env, name=full):
    return server_env(env, name)["PYN_TRUSTED_PROXY_ADDRESSES"]


def address(name, service, env=base):
    return load(name, env)["services"][service]["networks"]["app-proxy"]["ipv4_address"]


for name in (full, "docker-compose.web.yml"):
    check(f"{name}: web and caddy have fixed addresses on the app-proxy network",
          (address(name, "web"), address(name, "caddy")) == ("10.213.119.130", "10.213.119.131"))
check("the full file trusts exactly the web and caddy containers", proxies(base) == f'{address(full, "web")},{address(full, "caddy")}')
check("PYN_NETWORK_PREFIX moves the containers and the trusted list together",
      proxies(dict(base, PYN_NETWORK_PREFIX="10.9.8")) == "10.9.8.130,10.9.8.131"
      and address(full, "web", dict(base, PYN_NETWORK_PREFIX="10.9.8")) == "10.9.8.130")
check("the server-only file trusts the proxy network's gateway", proxies(base, "docker-compose.server.yml") == "10.213.119.1"
      and load("docker-compose.server.yml", base)["networks"]["app-proxy"]["ipam"]["config"][0]["gateway"] == "10.213.119.1")
for name in (full, "docker-compose.server.yml"):
    check(f"{name}: an explicit PYN_TRUSTED_PROXY_ADDRESSES wins", proxies(dict(base, PYN_TRUSTED_PROXY_ADDRESSES="192.0.2.1"), name) == "192.0.2.1")
def networks(name, service):
    got = load(name, base)["services"][service].get("networks", ["default"])
    return set(got)


for name in (full, "docker-compose.web.yml", "docker-compose.server.yml"):
    doc = load(name, base)
    check(f"{name}: every service a user's proxy may call stays on the default network",
          all("default" in networks(name, s) for s in doc["services"] if s != "caddy"))
    check(f"{name}: the fixed network sorts before default", min(["default", "app-proxy"]) == "app-proxy" and "app-proxy" in doc["networks"])
check("the database is not on the app-proxy network", all(networks(n, "db") == {"default"} for n in (full, "docker-compose.server.yml")))
check("the web container calls the server by a name only the app-proxy network resolves",
      load(full, base)["services"]["web"]["environment"]["PYN_API_URL"] == "https://server-api:7879"
      and load(full, base)["services"]["server"]["networks"]["app-proxy"]["aliases"] == ["server-api"])
check("the server publish and volumes are as before",
      server["ports"] == ["127.0.0.1:7878:7878"] and "pyn-objects:/data" in server["volumes"])
check("the full file's volumes are the database, objects and caddy's", set(load(full, base)["volumes"]) == {"pyn-db", "pyn-db-ca", "pyn-db-ca-key", "pyn-internal-ca-key", "pyn-internal-tls", "pyn-objects", "caddy-data", "caddy-config"})

# Internal encryption: the server's TLS port, the generated certificate and the opt-out.
for name in (full, "docker-compose.server.yml"):
    doc = load(name, base)
    srv, init = doc["services"]["server"], doc["services"]["tls-init"]
    check(f"{name}: the server listens with TLS on 7879 with the generated files",
          srv["environment"]["PYN_TLS_ADDR"] == "0.0.0.0:7879" and srv["environment"]["PYN_TLS_CERT_FILE"] == "/run/pyn-tls/server.crt"
          and srv["environment"]["PYN_TLS_KEY_FILE"] == "/run/pyn-tls/server.key")
    check(f"{name}: the server waits for the certificate and sees it read-only, never the CA key",
          srv["depends_on"]["tls-init"] == {"condition": "service_completed_successfully"} and "pyn-internal-tls:/run/pyn-tls:ro" in srv["volumes"]
          and not any("internal-ca-key" in v for v in srv["volumes"]))
    check(f"{name}: an empty PYN_INTERNAL_TLS turns the server's TLS port and the generator off",
          load(name, dict(base, PYN_INTERNAL_TLS=""))["services"]["server"]["environment"]["PYN_TLS_ADDR"] == ""
          and load(name, dict(base, PYN_INTERNAL_TLS=""))["services"]["tls-init"]["environment"]["PYN_INTERNAL_TLS"] == "")
    check(f"{name}: the certificate names the service and takes extra names", "DNS:server-api,DNS:server,DNS:localhost" in init["entrypoint"][2] and "PYN_INTERNAL_TLS_SAN" in init["entrypoint"][2])
    check(f"{name}: the generator keeps the CA and key in volumes and has only the chown and fowner capabilities",
          "pyn-internal-ca-key:/var/lib/pyn-internal-ca" in init["volumes"] and init["cap_drop"] == ["ALL"] and init["cap_add"] == ["CHOWN", "FOWNER"])
for name in (full, "docker-compose.web.yml"):
    on = load(name, dict(base, PYN_INTERNAL_WEB_TLS="true"))["services"]["web"]["environment"]
    off = load(name, base)["services"]["web"]["environment"]
    check(f"{name}: the web app serves its own certificate only with PYN_INTERNAL_WEB_TLS",
          (on["PYN_TLS_CERT_FILE"], on["PYN_TLS_KEY_FILE"]) == ("/run/pyn-tls/web.crt", "/run/pyn-tls/web.key")
          and not off["PYN_TLS_CERT_FILE"] and not off["PYN_TLS_KEY_FILE"])
    script = load(name, base)["services"]["tls-init"]["entrypoint"][2]
    check(f"{name}: the web certificate names the web service and its key belongs to the web user",
          'issue web 101 "DNS:web,' in script and "PYN_INTERNAL_TLS_WEB_SAN" in script)
check("every Compose file's tls-init is the same service",
      load(full, base)["services"]["tls-init"] == load("docker-compose.web.yml", base)["services"]["tls-init"]
      == load("docker-compose.server.yml", base)["services"]["tls-init"])
check("the full file's web app verifies the server against the internal CA",
      load(full, base)["services"]["web"]["environment"]["PYN_API_CA_FILE"] == "/run/pyn-tls/ca.crt"
      and load(full, dict(base, PYN_INTERNAL_TLS=""))["services"]["web"]["environment"]["PYN_API_CA_FILE"] == "")
check("the server-only file publishes the TLS port on loopback", "127.0.0.1:7879:7879" in load("docker-compose.server.yml", base)["services"]["server"]["ports"])

# The bundled database: TLS 1.3 and verified by the server. deploy/docker-compose.yml is the source for the other files.
shipped = {n: load(n, base) for n in (full, "docker-compose.server.yml", os.path.join("..", "docker-compose.yml"))}
script = shipped[full]["services"]["db"]["entrypoint"][2]


def database(doc):
    return {k: v for k, v in doc["services"]["db"].items() if k not in ("image", "logging")}


def database_url(doc):
    return doc["services"]["server"]["environment"]["PYN_DATABASE_URL"]


check("the database serves TLS 1.3 only", "-c ssl=on -c ssl_min_protocol_version=TLSv1.3" in script)
check("the database certificate names the service", "DNS:db," in script)
check("the database refuses unencrypted TCP, and a command can replace the rules",
      "'hostnossl all all all reject'" in script and '"$1" -c hba_file=/etc/pyn-db-server/pg_hba.conf "${@:2}"' in script
      and shipped[full]["services"]["db"]["command"] == ["postgres"])
for name, doc in shipped.items():
    db, srv = doc["services"]["db"], doc["services"]["server"]
    check(f"{name}: the server keeps content in /data, and an empty PYN_DATA_DIR reaches it empty",
          srv["environment"]["PYN_DATA_DIR"] == "/data" and load(name, dict(base, PYN_DATA_DIR=""))["services"]["server"]["environment"]["PYN_DATA_DIR"] == "")
    check(f"{name}: the server gets longer to stop than its 30s shutdown grace", srv.get("stop_grace_period") == "45s")
    check(f"{name}: the database service is the source's, image and logging aside", database(doc) == database(shipped[full]))
    check(f"{name}: the server's database URL is the source's", database_url(doc) == database_url(shipped[full]))
    check(f"{name}: the server verifies the database certificate and name",
          database_url(doc).endswith("@db:5432/pyn?sslmode=verify-full&sslrootcert=/run/pyn-db-ca/ca.crt"))
    check(f"{name}: no plaintext or TLS 1.2 opt-out", not any(k.startswith("PYN_DATABASE_ALLOW") for k in srv["environment"]))
    check(f"{name}: the server sees only the CA certificate, read-only",
          "pyn-db-ca:/run/pyn-db-ca:ro" in srv["volumes"] and not any("pyn-db-ca-key" in v for v in srv["volumes"]))
    check(f"{name}: the CA and its key are kept in volumes",
          {"pyn-db-ca-key:/var/lib/pyn-db-ca", "pyn-db-ca:/run/pyn-db-ca"} <= set(db["volumes"]) and {"pyn-db-ca", "pyn-db-ca-key"} <= set(doc["volumes"]))

web_env = lambda env: load(os.path.join("..", "docker-compose.yml"), env)["services"]["web"]["environment"]
check("the checkout's file passes PYN_BEHIND_PROXY to the web app, empty unless set",
      web_env(base)["PYN_BEHIND_PROXY"] in ("", None) and web_env(dict(base, PYN_BEHIND_PROXY="true"))["PYN_BEHIND_PROXY"] == "true")

for example in (".env.example", ".env.web.example"):
    with open(os.path.join(root, example)) as f:
        txt = f.read()
    check(f"{example}: no TLS-mode settings remain", not re.search(r"PYN_TLS|PYN_TRUSTED_PROXY_RANGES|CF_TOKEN|PYN_ACCESS_LOG|pyn-tls", txt))
    check(f"{example}: the Caddy settings are present and commented", "# COMPOSE_PROFILES=caddy" in txt and "# PYN_CADDY_IMAGE=" in txt)
    check(f"{example}: the Caddy block lists only the profile and the site as settings to write",
          "# COMPOSE_PROFILES=caddy" in txt and "# PYN_SITE=pyn.example.com" in txt and "PYN_TRUSTED_PROXY_ADDRESSES" not in re.sub(r"(?m)^#.*$", "", txt))

with open(os.path.join(root, "docker-compose.server.yml")) as f:
    check("the server-only file has no web, caddy or nginx settings", not re.search(r"PYN_SITE|caddy|nginx|pyn-web", f.read()))


def real_render(env_lines, name="docker-compose.yml", service="server"):
    """With Docker present, renders a file for real and returns one service; None when Docker is missing."""
    import json
    import shutil
    import subprocess
    import tempfile

    if shutil.which("docker") is None or subprocess.run(["docker", "compose", "version"], capture_output=True).returncode != 0:
        return None
    with tempfile.TemporaryDirectory() as d:
        shutil.copy(os.path.join(root, name), os.path.join(d, "docker-compose.yml"))
        with open(os.path.join(d, ".env"), "w") as f:
            f.write("\n".join(env_lines) + "\n")
        out = subprocess.run(["docker", "compose", "--project-directory", d, "config", "--format", "json"], capture_output=True, text=True, cwd=d)
        if out.returncode != 0:
            print(out.stderr, file=sys.stderr)
            return {}
        return json.loads(out.stdout)["services"][service]


required = ["PYN_SERVER_VERSION=v0.1.2", "PYN_WEB_VERSION=v0.1.5", "POSTGRES_PASSWORD=x", "PYN_SECRET_KEY=y"]
for label, extra, want in (
    ("plain", [], "http://localhost:8080"),
    ("site", ["PYN_SITE=pyn.example.com"], "https://pyn.example.com"),
    ("explicit", ["PYN_SITE=pyn.example.com", "PYN_PUBLIC_URL=https://other.example.com"], "https://other.example.com"),
    ("old", ["PYN_PUBLIC_URL=http://192.168.1.20:8080"], "http://192.168.1.20:8080"),
):
    got = real_render(required + extra)
    got = got and got["environment"]
    if got is None:
        print("skip real docker compose config (Docker not available)")
        break
    check(f"docker compose config ({label}): PYN_PUBLIC_URL is {want}", got.get("PYN_PUBLIC_URL") == want and got.get("PYN_TRUSTED_PROXY_ADDRESSES") == "10.213.119.130,10.213.119.131")

web_required = ["PYN_WEB_VERSION=v0.1.5", "PYN_API_URL=https://pyn.example.com"]
for label, extra, source, path in (("unset", [], "/dev/null", ""), ("a CA file", ["PYN_API_CA_FILE=/etc/ssl/ca.pem"], "/etc/ssl/ca.pem", "/etc/pyn/api-ca.pem")):
    got = real_render(web_required + extra, "docker-compose.web.yml", "web")
    if got is None:
        break
    check(f"docker compose config (web only, {label}): the CA mount",
          bool(got) and got["volumes"][0]["source"] == source and got["environment"].get("PYN_API_CA_FILE", "") == path)

if failures:
    print(f"{failures} test(s) failed", file=sys.stderr)
    sys.exit(1)
print("compose tests passed")
