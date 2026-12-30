"""iCloud simulado para las pruebas: SRP, 2FA, sesión, Drive y Notas en memoria. Uso: fake_icloud.py PUERTO"""
import base64, hashlib, json, sys, uuid, zlib
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

import srp._pysrp as srp
from pyicloud.services.notes.encoding import validate_rich_document
from pyicloud.services.notes.protobuf import notes_pb2

srp.rfc5054_enable()
srp.no_username_in_x()
PORT = int(sys.argv[1])
BASE = f"http://127.0.0.1:{PORT}"
USER, PASSWORD, CODE = "yo@example.com", "clave ñandú", "123456"
ZONE = "com.apple.CloudDocs"
ROOT, TRASH = f"FOLDER::{ZONE}::root", f"FOLDER::{ZONE}::TRASH_ROOT"
S = {"protocol": "s2k", "inits": 0, "cookie": None, "logins": 0, "verifier": None, "pcs": False, "consent": 0, "trusted": False, "log": []}
nodes, blobs, slots = {}, {}, {}


def add(parent, name, kind="FOLDER", data=None, **extra):
    key = str(uuid.uuid4()).upper()
    node = {"drivewsid": f"{kind}::{ZONE}::{key}", "docwsid": key, "zone": ZONE, "type": kind, "etag": "1", "parent": parent,
            "dateModified": "2026-12-01T10:00:00Z", **extra}
    rename(node, name)
    if data is not None:
        node["size"], blobs[key] = len(data), data
    nodes[node["drivewsid"]] = node
    return node


def rename(node, name):
    node.pop("extension", None)
    node["name"] = name
    if node["type"] == "FILE" and "." in name:
        node["name"], node["extension"] = name.rsplit(".", 1)


nodes[ROOT] = {"drivewsid": ROOT, "docwsid": "root", "zone": ZONE, "type": "FOLDER", "etag": "0", "name": "", "parent": None}
nodes[TRASH] = {"drivewsid": TRASH, "docwsid": "TRASH", "zone": ZONE, "type": "FOLDER", "etag": "0", "name": "", "parent": None}
docs = add(ROOT, "Documentos")
add(ROOT, "Pages", "APP_LIBRARY")
add(ROOT, "Equipo", shareID={"zoneID": {"zoneName": "x"}})
add(docs["drivewsid"], "An\u0303o.txt", "FILE", "¡Hola desde Drive!".encode())  # ñ descompuesta, como en macOS
add(docs["drivewsid"], "vacío.txt", "FILE", b"")
add(docs["drivewsid"], "foto.bin", "FILE", b"\x00\xff" * 5000)
add(docs["drivewsid"], "Carta.pages", "FILE", b"PK-paquete", package=True)


# Notas
records = {}
DEFAULT, NTRASH = "DefaultFolder-CloudKit", "TrashFolder-CloudKit"


def b64(text):
    return base64.b64encode(text if isinstance(text, bytes) else text.encode()).decode()


def ref(name):
    return {"recordName": name, "action": "VALIDATE", "zoneID": {"zoneName": "Notes"}}


def record(name, kind, fields, **extra):
    records[name] = {"recordName": name, "recordType": kind, "recordChangeTag": "a1", "shortGUID": "g" + name,
                     "fields": {k: {"value": v, "type": "X"} for k, v in fields.items()}, **extra}


def folder(name, title, parent=None, **extra):
    record(name, "Folder", {"TitleEncrypted": b64(title), **({"ParentFolder": ref(parent)} if parent else {})}, **extra)


def note(name, title, runs, where=DEFAULT, kind="Note", when=1, asset=False, **extra):
    """runs: (texto, estilo, extras del tramo)"""
    store = notes_pb2.NoteStoreProto()
    body = store.document.note
    body.note_text = "".join(r[0] for r in runs)
    for text, style, more in runs:
        run = body.attribute_run.add(length=len(text.encode("utf-16-le")) // 2)
        run.paragraph_style.style_type = style
        for key, value in more.items():
            if key == "done":
                run.paragraph_style.checklist.done = value
            elif key == "indent":
                run.paragraph_style.indent_amount = value
            elif key == "object":
                run.attachment_info.attachment_identifier, run.attachment_info.type_uti = value
            else:
                setattr(run, key, value)
    data = zlib.compress(store.SerializeToString())
    text = {"TextDataAsset": {"downloadURL": BASE + "/content/" + name + "-${f}"}} if asset else {"TextDataEncrypted": b64(data)}
    blobs[name + "-nota"] = data
    record(name, kind, {"TitleEncrypted": b64(title), "SnippetEncrypted": b64("resumen"), "ModificationDate": 1767000000000 + when,
                        "CreationDate": 1767000000000, "Folder": ref(where), "Folders": [ref(where)], "Deleted": 0, **text}, **extra)


folder(DEFAULT, "Notes")
folder(NTRASH, "Recently Deleted")
folder("trabajo", "Trabajo")
folder("ideas", "Ideas", "trabajo")
folder("equipo", "Equipo", share={"recordName": "s"})
note("n1", "Compras 🛒", [("Compras 🛒\n", 0, {}), ("Leche\n", 103, {"done": 1}), ("Pan de ", 103, {}), ("ají\n", 103, {"font_weight": 1}),
                         ("uno\n", 102, {}), ("sub\n", 102, {"indent": 1}), ("dos\n", 102, {}), ("sitio", 3, {"link": "https://example.com"}), ("\n", 3, {}),
                         ("\ufffc", 3, {"object": ("t1", "com.apple.notes.inlinetextattachment.hashtag")}), (" ", 3, {}),
                         ("\ufffc", 3, {"object": ("i1", "public.jpeg")}), ("\n", 3, {})], when=5)
record("t1", "InlineAttachment", {"AltTextEncrypted": b64("#casa")})
note("n2", "Larga", [("Larga\n", 0, {}), ("texto escondido en archivo\n", 3, {})], "ideas", asset=True, when=4)
note("n3", "Clave", [("x", 3, {})], kind="PasswordProtectedNote", when=3)
note("n4", "Vieja", [("Vieja\n", 0, {})], NTRASH, when=9)
note("n5", "De todos", [("De todos\n", 0, {})], "equipo", when=2)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def out(self, status, body=None, headers=(), raw=None):
        data = raw if raw is not None else json.dumps(body if body is not None else {}).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json" if raw is None else "application/octet-stream")
        self.send_header("Content-Length", str(len(data)))
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(data)

    def handle_any(self):
        url = urlsplit(self.path)
        self.query = {k: v[0] for k, v in parse_qs(url.query).items()}
        self.raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        try:
            self.json = json.loads(self.raw)
        except ValueError:
            self.json = None
        S["log"].append(f"{self.command} {url.path}")
        part = url.path.split("/")[1]
        getattr(self, "do_" + part)(url.path[len(part) + 1:])

    do_GET = do_POST = do_PUT = handle_any

    # Control de las pruebas
    def do_test(self, path):
        if self.json:
            S.update(self.json)
        self.out(200, {k: v for k, v in S.items() if k != "verifier"})

    # idmsa.apple.com
    def do_auth(self, path):
        if path == "/authorize/signin":
            return self.out(200, headers=[("scnt", "scnt-1"), ("X-Apple-ID-Session-Id", "sid-1"), ("X-Apple-Auth-Attributes", "attr")])
        if self.headers.get("scnt") != "scnt-1" or self.headers.get("X-Apple-ID-Session-Id") != "sid-1":
            return self.out(400, {"serviceErrors": [{"code": "x", "message": "faltan cabeceras"}]})
        if path == "/signin/init":
            S["inits"] += 1
            if S["inits"] == 1:
                return self.out(400, {"iteration": 0, "serviceErrors": [{"code": "-900007"}]})
            digest = hashlib.sha256(PASSWORD.encode()).digest()
            if S["protocol"] == "s2k_fo":
                digest = digest.hex().encode()
            salt = b"sal de prueba 16"
            key = hashlib.pbkdf2_hmac("sha256", digest, salt, 1500, 32)
            a = base64.b64decode(self.json["a"])
            # create_salted_verification_key elige la sal, así que se calcula v aquí con el mismo grupo.
            n, g = srp.get_ng(srp.NG_2048, None, None)
            x = int.from_bytes(hashlib.sha256(salt + hashlib.sha256(b":" + key).digest()).digest(), "big")
            v = pow(g, x, n).to_bytes(256, "big")
            S["verifier"] = srp.Verifier(self.json["accountName"], salt, v, a, hash_alg=srp.SHA256, ng_type=srp.NG_2048)
            _, b = S["verifier"].get_challenge()
            return self.out(200, {"salt": base64.b64encode(salt).decode(), "b": base64.b64encode(b).decode(), "c": "c1",
                                  "iteration": 1500, "protocol": S["protocol"]})
        if path == "/signin/complete":
            m2 = S["verifier"].verify_session(base64.b64decode(self.json["m1"]))
            if self.json["accountName"] != USER or m2 is None or m2 != base64.b64decode(self.json["m2"]):
                return self.out(401, {"serviceErrors": [{"code": "-20101", "message": "incorrecto"}]})
            S["trusted"] = self.json["trustTokens"] == ["confianza"]
            return self.out(200 if S["trusted"] else 409, {"authType": "hsa2"}, [("X-Apple-Session-Token", "sesion")])
        if path == "":
            phone = {"id": 7, "nonFTEU": False, "pushMode": "sms", "numberWithDialCode": "+56 •••• 78"}
            return self.out(200, {"trustedPhoneNumbers": [phone], "phoneNumberVerification": {"trustedPhoneNumber": phone}})
        if path == "/verify/phone":
            assert self.command == "PUT" and self.json == {"phoneNumber": {"id": 7, "nonFTEU": False}, "mode": "sms"}
            return self.out(200)
        if path in ("/verify/phone/securitycode", "/verify/trusteddevice/securitycode"):
            good = self.json["securityCode"]["code"] == CODE
            S["trusted"] = good
            return self.out(409 if good else 400, {"authType": "hsa2", "securityCode": {"code": "x", "valid": good}})
        if path == "/2sv/trust":
            assert S["trusted"]
            return self.out(200, headers=[("X-Apple-TwoSV-Trust-Token", "confianza"), ("X-Apple-Session-Token", "sesion")])
        self.out(404)

    # setup.icloud.com
    def account(self):
        return {"dsInfo": {"dsid": "42"}, "hsaTrustedBrowser": True,
                "webservices": {"drivews": {"url": BASE + "/drivews"}, "docws": {"url": S.get("docws") or BASE + "/docws"},
                                "ckdatabasews": {"url": BASE + "/ck"}}}

    def logged(self):
        return S["cookie"] and f"X-APPLE-WEBAUTH-TOKEN={S['cookie']}" in (self.headers.get("Cookie") or "")

    def do_setup(self, path):
        if path == "/accountLogin":
            if self.json["dsWebAuthToken"] != "sesion" or self.json["trustToken"] != "confianza":
                return self.out(421, {"error": 1})
            S["logins"] += 1
            S["cookie"] = f"galleta{S['logins']}"
            return self.out(200, self.account(), [("Set-Cookie", f"X-APPLE-WEBAUTH-TOKEN={S['cookie']}; Path=/; HttpOnly"),
                                                  ("Set-Cookie", 'X-APPLE-WEBAUTH-VALIDATE="v=1:t=SUBIDA:x"; Path=/')])
        if not self.logged():
            return self.out(421, {"reason": "Missing X-APPLE-WEBAUTH-TOKEN cookie"})
        if path == "/validate":
            return self.out(200, self.account())
        if path == "/requestWebAccessState":
            return self.out(200, {"isICDRSDisabled": S["pcs"], "isDeviceConsentedForPCS": S["consent"] > 0})
        if path == "/enableDeviceConsentForPCS":
            S["consent"] = 1
            return self.out(200, {"isDeviceConsentNotificationSent": True})
        if path == "/requestPCS":
            assert self.json["appName"] in ("iclouddrive", "notes3")
            return self.out(200, {"status": "success", "message": ""})
        if path == "/logout":
            S["cookie"] = None
            return self.out(200, {"success": True})
        self.out(404)

    # Drive
    def shown(self, node):
        return {k: v for k, v in node.items() if k not in ("parent", "package")}

    def do_drivews(self, path):
        if not self.logged() or self.query.get("dsid") != "42":
            return self.out(421)
        if path == "/retrieveItemDetailsInFolders":
            node = nodes[self.json[0]["drivewsid"]]
            if node.get("shareID"):
                assert self.json[0]["shareID"] == node["shareID"]
            items = [self.shown(n) for n in nodes.values() if n["parent"] == node["drivewsid"]]
            return self.out(200, [{**self.shown(node), "items": items, "status": "OK"}])
        if path == "/createFolders":
            made = [add(self.json["destinationDrivewsId"], f["name"]) for f in self.json["folders"]]
            return self.out(200, {"folders": [{**self.shown(n), "status": "OK"} for n in made]})
        done = []
        for item in self.json["items"]:
            node = nodes[item["drivewsid"]]
            if item["etag"] != node["etag"] or S.get("conflict"):
                done.append({"drivewsid": item["drivewsid"], "status": "ETAG_CONFLICT"})
                continue
            node["etag"] = str(int(node["etag"]) + 1)
            if path == "/renameItems":
                rename(node, item["name"])
            elif path == "/moveItems":
                node["parent"] = self.json["destinationDrivewsId"]
            elif path == "/moveItemsToTrash":
                node["restorePath"], node["old"], node["parent"] = "Documentos", node["parent"], TRASH
            elif path == "/putBackItemsFromTrash":
                node["parent"] = node.pop("old")
                node.pop("restorePath")
            elif path == "/deleteItems":
                assert node["parent"] == TRASH
                del nodes[item["drivewsid"]]
            done.append({"drivewsid": item["drivewsid"], "status": "OK"})
        self.out(200, {"items": done})

    def do_docws(self, path):
        if not self.logged():
            return self.out(421)
        if path == f"/ws/{ZONE}/download/by_id":
            node = next(n for n in nodes.values() if n["docwsid"] == self.query["document_id"])
            assert node["size"], "iCloud responde 400 con archivos vacíos"
            key = "package_token" if node.get("package") else "data_token"
            return self.out(200, {key: {"url": f"{BASE}/content/{node['docwsid']}"}})
        assert self.query["token"] == "SUBIDA"
        if path == f"/ws/{ZONE}/upload/web":
            key = str(uuid.uuid4()).upper()
            slots[key] = self.json
            return self.out(200, [{"document_id": key, "url": f"{BASE}/content/{key}"}])
        if path == f"/ws/{ZONE}/update/documents":
            key, target = self.json["document_id"], self.json["path"]
            assert self.json["data"]["signature"] == "firma"
            folder = next(n for n in nodes.values() if n["docwsid"] == target["starting_document_id"])
            add(folder["drivewsid"], target["path"], "FILE", blobs.pop(key))
            return self.out(200, {"status": {"status_code": 0}, "results": [{"status": {"status_code": 0}}]})
        self.out(404)

    # CloudKit
    def do_ck(self, path):
        if not self.logged():
            return self.out(421)
        action = path.removeprefix("/database/1/com.apple.notes/production/private")
        if action == "/changes/zone":
            zone = self.json["zones"][0]
            found = [r for r in records.values() if r["recordType"] in zone["desiredRecordTypes"]]
            start = int(zone.get("syncToken") or 0)
            page = [{**r, "fields": {k: v for k, v in r["fields"].items() if k in zone["desiredKeys"]}} for r in found[start:start + 2]]
            return self.out(200, {"zones": [{"records": page, "moreComing": start + 2 < len(found), "syncToken": str(start + 2)}]})
        if action == "/records/lookup":
            missing = {"serverErrorCode": "NOT_FOUND"}
            return self.out(200, {"records": [records.get(r["recordName"]) or {**r, **missing} for r in self.json["records"]]})
        assert action == "/records/modify"
        operation, = self.json["operations"]
        new, name = operation["record"], operation["record"]["recordName"]
        old = records.get(name)
        if operation["operationType"] == "create":
            assert old is None
            validate_rich_document(base64.b64decode(new["fields"]["TextDataEncrypted"]["value"]))
            fields = {k: v for k, v in new["fields"].items() if v}
            records[name] = {**new, "fields": {"Deleted": {"value": 0}, **fields}, "recordChangeTag": "b1", "shortGUID": "g"}
        elif old["recordChangeTag"] != new["recordChangeTag"] or S.get("conflict"):
            return self.out(200, {"records": [{"recordName": name, "serverErrorCode": "CONFLICT"}]})
        else:
            assert set(new["fields"]) == {"Folder", "Folders", "FoldersModificationDate"}, "mover no debe tocar el contenido"
            assert new["fields"]["Folder"]["value"]["recordName"] in records
            old["fields"].update(new["fields"])
            old["recordChangeTag"] += "+"
        if S.pop("cut", None):  # Se aplica, pero la respuesta se pierde.
            return self.close_connection_now()
        self.out(200, {"records": [records[name]]})

    def close_connection_now(self):
        self.close_connection = True
        self.connection.shutdown(2)

    def do_content(self, path):
        key = path[1:]
        if self.command == "GET":
            return self.out(200, raw=blobs[key])
        message = BytesParser().parsebytes(f"Content-Type: {self.headers['Content-Type']}\r\n\r\n".encode() + self.raw)
        blobs[key] = message.get_payload()[0].get_payload(decode=True)
        assert len(blobs[key]) == slots[key]["size"]
        self.out(200, {"singleFile": {"fileChecksum": "firma", "wrappingKey": "k", "referenceChecksum": "r",
                                      "size": len(blobs[key]), "receipt": "recibo"}})


ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
