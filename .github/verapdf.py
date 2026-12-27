# SPDX-License-Identifier: MPL-2.0
"""Extract the pinned veraPDF CLI in the runner's temporary directory."""
from hashlib import sha256
from io import BytesIO
from os import environ
from pathlib import Path
from urllib.request import urlopen
from zipfile import ZipFile

url = "https://software.verapdf.org/releases/1.30/verapdf-greenfield-1.30.4-installer.zip"
with urlopen(url, timeout=90) as response:
    download = response.read(34_000_000)
if sha256(download).hexdigest() != "04415ef3f149526a3048b9889723e81320ddf013bd891bcc7f0f297f3eadcc23":
    raise ValueError("Unexpected veraPDF installer")
with ZipFile(BytesIO(download)) as archive:
    installer = archive.read(next(p for p in archive.namelist() if p.endswith(".jar")))
with ZipFile(BytesIO(installer)) as archive:
    payload = archive.read("resources/packs/pack-veraPDF CLI")
# IzPack appends the launch scripts after the end of the CLI ZIP directory.
jar = payload[: payload.rindex(b"PK\x05\x06") + 22]
if sha256(jar).hexdigest() != "61f833f6766ca277784fe70b2048161b2ca65ee0de2f3ba092b822ba883c63ac":
    raise ValueError("Unexpected veraPDF CLI")
path = Path(environ["RUNNER_TEMP"]) / "verapdf.jar"
path.write_bytes(jar)
with open(environ["GITHUB_ENV"], "a", encoding="utf-8") as env:
    print(f"WATHAEQ_VERAPDF_JAR={path}", file=env)
