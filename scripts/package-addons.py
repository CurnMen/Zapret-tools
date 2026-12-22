#!/usr/bin/env python3
"""Собирает аддоны и упаковывает их в отдельные zip-пакеты.

Использование:
  python scripts/package-addons.py            # собрать release и упаковать
  python scripts/package-addons.py --no-build # упаковать уже собранное

Результат: dist/addons/<id>-addon-<version>.zip (в корне архива manifest.json).
"""

import json
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DIST = ROOT / "dist" / "addons"
TARGET = ROOT / "target" / "release"
ADDONS = ["zapret", "switcher", "avalon"]


def run_build():
    cmd = [
        "cargo",
        "build",
        "--release",
        "-p",
        "zapret-addon",
        "-p",
        "switcher-addon",
        "-p",
        "avalon-addon",
    ]
    print("+", " ".join(cmd))
    subprocess.run(cmd, cwd=ROOT, check=True)


def package(addon: str):
    src = ROOT / "addons" / addon
    manifest = json.loads((src / "manifest.json").read_text(encoding="utf-8"))
    exe = TARGET / Path(manifest["backend"]).name
    if not exe.is_file():
        raise SystemExit(f"Не найден собранный бэкенд: {exe}")
    stage = DIST / ".stage" / addon
    if stage.exists():
        shutil.rmtree(stage)
    (stage / Path(manifest["backend"]).parent).mkdir(parents=True, exist_ok=True)

    shutil.copy2(src / "manifest.json", stage / "manifest.json")
    for key in ("icon", "style"):
        value = manifest.get(key)
        if value:
            dst = stage / value
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src / value, dst)
    for value in (manifest["ui"], manifest["script"]):
        dst = stage / value
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src / value, dst)
    shutil.copy2(exe, stage / manifest["backend"])
    # Аддон может поставлять ресурсы (карты, картинки, Tesseract) в корень пакета.
    resources = src / "resources"
    if resources.is_dir():
        shutil.copytree(resources, stage, dirs_exist_ok=True)

    archive = DIST / f"{addon}-addon-{manifest['version']}.zip"
    if archive.exists():
        archive.unlink()
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as zf:
        for path in sorted(stage.rglob("*")):
            if path.is_file():
                zf.write(path, path.relative_to(stage).as_posix())
    print(f"готово: {archive.relative_to(ROOT)} ({archive.stat().st_size / 1024:.0f} КБ)")
    return archive


def main():
    if "--no-build" not in sys.argv:
        run_build()
    DIST.mkdir(parents=True, exist_ok=True)
    for addon in ADDONS:
        package(addon)
    shutil.rmtree(DIST / ".stage", ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
