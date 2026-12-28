#!/usr/bin/env python3
"""E2E real de la UI Tauri (WebKitGTK) para DJI Data Manager.

Requisitos:
  - Linux con DISPLAY (X11/XWayland) accesible.
  - `WebKitWebDriver` en PATH (paquete webkit2gtk).
  - `tauri-driver` instalado (`cargo install tauri-driver --locked`).
  - Binario compilado: `pnpm tauri build --debug --no-bundle` en apps/desktop.

Uso:
  python3 scripts/ui_e2e.py [--binary target/debug/dji-desktop] [--port 4455]

El test NO toca la cámara real ni datos del usuario: todo corre en `.tmp/ui-e2e`
con XDG temporales (data, config, state) y fixtures sintéticos. El diálogo nativo
de carpeta no se automatiza; para activar una fuente se invoca el mismo comando
Tauri `scan_folder` desde la ventana y luego se pulsa el botón real "Actualizar".

Cubre:
  A. Copia en carpeta sin permiso de borrado => tags pendientes, modal accesible
     (foco, Escape), confirmación y limpieza explícita.
  B. Copia + limpieza automática con selección parcial, JPG/DNG/MP4/LRF,
     panoramas, colisiones de nombres, estados de solo lectura.
  C. Pestañas Biblioteca/Actividad, búsqueda, Rendimiento (fases, ítems lentos,
     muestras), ruta de log JSONL y validez de líneas.
  D. Cancelación desde el dock sticky durante una copia grande, visible aun con
     scroll al final; token viejo rechazado; sin tags ni temporales.
  E. Cancelación desde el dock durante una limpieza con tags pendientes; lo ya
     borrado no se revierte y el resto se limpia en un reintento.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

JPG1 = "DCIM/DJI_001/DJI_20261126092503_0001_D.JPG"
DNG1 = "DCIM/DJI_001/DJI_20261126092503_0001_D.DNG"
MP4_1 = "DCIM/DJI_001/DJI_20261126092504_0002_D.MP4"
LRF1 = "DCIM/DJI_001/DJI_20261126092504_0002_D.LRF"
ORPHAN_LRF = "DCIM/DJI_001/DJI_20261126092505_0003_D.LRF"
EXTRA_JPG = "DCIM/DJI_001/DJI_20261126092506_0004_D.JPG"
PANO_A = "DCIM/PANORAMA/001_0010/PANO_0001.JPG"
PANO_B = "DCIM/PANORAMA/001_0011/PANO_0001.JPG"
PANO_EPOCH = 1_795_000_000


def write_file(root: Path, rel: str, data: bytes) -> Path:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


def write_sparse(root: Path, rel: str, size: int) -> Path:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("wb") as handle:
        handle.truncate(size)
    return path


def regular_files(root: Path) -> list[Path]:
    if not root.exists():
        return []
    return sorted(p for p in root.rglob("*") if p.is_file())


def no_temp_files(root: Path) -> bool:
    return all(not p.name.startswith(".dji-tmp-") for p in regular_files(root))


class WebDriver:
    def __init__(self, port: int):
        self.base = f"http://127.0.0.1:{port}"
        self.session_id: str | None = None

    def request(self, method: str, path: str, data=None, timeout: float = 60):
        body = None if data is None else json.dumps(data).encode()
        req = urllib.request.Request(
            self.base + path,
            data=body,
            method=method,
            headers={"Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode()
                return json.loads(raw) if raw else {}
        except urllib.error.HTTPError as err:
            detail = err.read().decode(errors="replace")
            raise RuntimeError(f"WebDriver HTTP {err.code} {method} {path}: {detail}") from err

    def wait_ready(self, timeout: float = 15):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                status = self.request("GET", "/status", timeout=2)
                if status.get("value", {}).get("ready"):
                    return
            except Exception:
                time.sleep(0.2)
        raise RuntimeError("tauri-driver no respondió en /status")

    def start_session(self, binary: Path):
        caps = {
            "capabilities": {
                "alwaysMatch": {
                    "tauri:options": {"application": str(binary)},
                }
            }
        }
        resp = self.request("POST", "/session", caps, timeout=90)
        value = resp["value"]
        self.session_id = value["sessionId"]
        self.request(
            "POST",
            f"/session/{self.session_id}/timeouts",
            {"script": 30000, "implicit": 0, "pageLoad": 30000},
        )

    def close_session(self):
        if self.session_id:
            try:
                self.request("DELETE", f"/session/{self.session_id}", timeout=15)
            except Exception:
                pass
            self.session_id = None

    def execute(self, script: str, args=None):
        resp = self.request(
            "POST",
            f"/session/{self.session_id}/execute/sync",
            {"script": script, "args": args or []},
        )
        return resp.get("value")

    def execute_async(self, script: str, args=None, timeout: float = 120):
        resp = self.request(
            "POST",
            f"/session/{self.session_id}/execute/async",
            {"script": script, "args": args or []},
            timeout=timeout,
        )
        return resp.get("value")

    def find(self, using: str, value: str):
        resp = self.request(
            "POST",
            f"/session/{self.session_id}/element",
            {"using": using, "value": value},
        )
        value = resp.get("value", {})
        return value.get("element-6066-11e4-a52e-4f735466cecf")

    def click_element(self, element_id: str):
        self.request(
            "POST",
            f"/session/{self.session_id}/element/{element_id}/click",
            {},
        )

    def body_text(self) -> str:
        return self.execute("return document.body.innerText;") or ""

    def screenshot_png(self) -> bytes:
        raw = self.request("GET", f"/session/{self.session_id}/screenshot").get("value", "")
        return base64.b64decode(raw)

    def invoke(self, command: str, args=None, timeout: float = 120):
        script = """
        const done = arguments[arguments.length - 1];
        window.__TAURI_INTERNALS__.invoke(arguments[0], arguments[1] || {}).then(
          v => done({ok: true, value: v}),
          e => done({ok: false, error: String(e)})
        );
        """
        result = self.execute_async(script, [command, args or {}], timeout=timeout)
        if not result or not result.get("ok"):
            raise AssertionError(f"invoke {command} falló: {result}")
        return result.get("value")


class UiE2E:
    def __init__(self, binary: Path, port: int):
        self.binary = binary
        self.port = port
        self.workdir = ROOT / ".tmp" / "ui-e2e"
        self.data_home = self.workdir / "data"
        self.state_home = self.workdir / "state"
        self.db_path = self.data_home / "dji-data-manager" / "catalog.sqlite3"
        self.wd = WebDriver(port)
        self.driver: subprocess.Popen | None = None

    # ---------- lifecycle ----------

    def setup(self):
        if not self.binary.exists():
            raise SystemExit(
                f"no existe el binario {self.binary}; compilalo con pnpm tauri build --debug --no-bundle"
            )
        if shutil.which("WebKitWebDriver") is None:
            raise SystemExit("falta WebKitWebDriver en PATH")
        driver_bin = shutil.which("tauri-driver") or str(Path.home() / ".cargo/bin/tauri-driver")
        if not Path(driver_bin).exists():
            raise SystemExit("falta tauri-driver; instalalo con cargo install tauri-driver --locked")
        if shutil.which("udisksctl") is None:
            print("aviso: falta udisksctl; la lista de volúmenes mostrará error, no afecta el fixture")

        if self.workdir.exists():
            for path in self.workdir.rglob("*"):
                if path.is_dir():
                    try:
                        path.chmod(0o755)
                    except OSError:
                        pass
            shutil.rmtree(self.workdir)
        self.workdir.mkdir(parents=True)
        self.data_home.mkdir(parents=True)
        self.state_home.mkdir(parents=True)
        config_home = self.workdir / "config"
        config_home.mkdir(parents=True)
        pictures_dir = self.workdir / "Imágenes"
        pictures_dir.mkdir(parents=True)
        (config_home / "user-dirs.dirs").write_text(
            f'XDG_PICTURES_DIR="{pictures_dir}"\n', encoding="utf-8"
        )

        env = os.environ.copy()
        env["XDG_DATA_HOME"] = str(self.data_home)
        env["XDG_CONFIG_HOME"] = str(config_home)
        env["XDG_STATE_HOME"] = str(self.state_home)
        env.pop("XDG_PICTURES_DIR", None)
        env.setdefault("DISPLAY", ":0")
        env["PATH"] = f"{Path.home() / '.cargo/bin'}:{env.get('PATH', '')}"
        log_path = self.workdir / "driver.log"
        self.log_file = log_path.open("w")
        self.driver = subprocess.Popen(
            [driver_bin, "--port", str(self.port)],
            env=env,
            stdout=self.log_file,
            stderr=subprocess.STDOUT,
        )
        try:
            self.wd.wait_ready()
            self.wd.start_session(self.binary)
        except Exception:
            self.dump_driver_log()
            self.teardown()
            raise

    def teardown(self):
        if self.wd.session_id:
            self.wd.close_session()
        if self.driver is not None:
            self.driver.terminate()
            try:
                self.driver.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.driver.kill()
            self.driver = None
        if getattr(self, "log_file", None):
            self.log_file.close()
            self.log_file = None
        subprocess.run(["pkill", "-f", str(self.binary)], check=False, capture_output=True)
        for path in self.workdir.rglob("*"):
            if path.is_dir():
                try:
                    path.chmod(0o755)
                except OSError:
                    pass

    def dump_driver_log(self):
        log_path = self.workdir / "driver.log"
        if log_path.exists():
            print("--- driver.log ---", file=sys.stderr)
            print(log_path.read_text(errors="replace")[-4000:], file=sys.stderr)

    # ---------- helpers ----------

    def wait_until(self, description: str, predicate, timeout: float = 30, interval: float = 0.12):
        deadline = time.time() + timeout
        last_error = None
        while time.time() < deadline:
            try:
                value = predicate()
                if value:
                    return value
            except Exception as err:
                last_error = err
            time.sleep(interval)
        extra = f" (último error: {last_error})" if last_error else ""
        raise AssertionError(f"timeout esperando {description}{extra}")

    def wait_body(self, needle: str, timeout: float = 30, absent: bool = False):
        def check():
            text = self.wd.body_text()
            return needle not in text if absent else needle in text

        self.wait_until(f"texto UI {'ausente' if absent else 'presente'}: {needle!r}", check, timeout)

    def click_xpath(self, xpath: str, label: str):
        element = self.wd.find("xpath", xpath)
        assert element, f"no se encontró {label}"
        try:
            self.wd.click_element(element)
        except RuntimeError:
            ok = self.wd.execute(
                """
                const el = document.evaluate(arguments[0], document, null,
                  XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
                if (!el) return false;
                el.click();
                return true;
                """,
                [xpath],
            )
            assert ok, f"no se pudo clickear {label}"

    def button_xpath(self, text: str, exact: bool = False) -> str:
        quoted = json.dumps(text, ensure_ascii=False)
        if exact:
            return f"//button[normalize-space(.)={quoted}]"
        return f"//button[contains(normalize-space(.), {quoted})]"

    def wait_button(self, contains: str, timeout: float = 30, enabled: bool = True, exact: bool = False):
        xpath = self.button_xpath(contains, exact=exact)

        def ready():
            return self.wd.execute(
                """
                const el = document.evaluate(arguments[0], document, null,
                  XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
                if (!el) return false;
                if (arguments[1] && el.disabled) return false;
                el.scrollIntoView({block: 'center', inline: 'center'});
                return true;
                """,
                [xpath, enabled],
            )

        self.wait_until(f"botón {contains!r}", ready, timeout)
        self.click_xpath(xpath, f"botón {contains!r}")

    def wait_button_absent(self, contains: str, exact: bool = False, timeout: float = 15):
        xpath = self.button_xpath(contains, exact=exact)
        self.wait_until(
            f"botón ausente {contains!r}",
            lambda: not self.wd.execute(
                """
                const el = document.evaluate(arguments[0], document, null,
                  XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
                return Boolean(el);
                """,
                [xpath],
            ),
            timeout,
        )

    def toggle_by_aria(self, aria_label: str):
        xpath = f"//input[@type='checkbox' and @aria-label={json.dumps(aria_label, ensure_ascii=False)}]"
        self.wait_until(
            f"checkbox {aria_label}",
            lambda: self.wd.execute(
                """
                const el = document.evaluate(arguments[0], document, null,
                  XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
                if (!el) return false;
                el.scrollIntoView({block: 'center', inline: 'center'});
                return !el.disabled;
                """,
                [xpath],
            ),
        )
        element = self.wd.find("xpath", xpath)
        assert element, f"no se encontró checkbox {aria_label}"
        try:
            self.wd.click_element(element)
        except RuntimeError:
            ok = self.wd.execute(
                """
                const el = document.evaluate(arguments[0], document, null,
                  XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
                if (!el) return false;
                el.click();
                return true;
                """,
                [xpath],
            )
            assert ok, f"no se pudo clickear checkbox {aria_label}"

    def toggle_file(self, rel_path: str):
        self.toggle_by_aria("Seleccionar " + rel_path)

    def db_query(self, sql: str, params=()):
        conn = sqlite3.connect(f"file:{self.db_path}?mode=ro", uri=True, timeout=5)
        try:
            return conn.execute(sql, params).fetchall()
        finally:
            conn.close()

    def wait_db(self, description: str, sql: str, params=(), predicate=bool, timeout: float = 30):
        def check():
            try:
                return predicate(self.db_query(sql, params))
            except sqlite3.Error:
                return False

        return self.wait_until(f"DB: {description}", check, timeout)

    def wait_idle(self, timeout: float = 60):
        def check():
            state = self.wd.invoke("get_state")
            if state.get("busy"):
                return False
            return not self.wd.execute(
                "return Boolean(document.querySelector('[data-testid=\"cancel-operation\"]'));"
            )

        self.wait_until("app ociosa", check, timeout)
        # Deja que la UI termine de aplicar el snapshot final.
        self.wait_until(
            "dock sin operación activa",
            lambda: not self.wd.execute("return Boolean(document.querySelector('.dock-busy'));"),
            timeout=5,
        )

    def scan_folder_external(self, folder: Path):
        result = self.wd.invoke("scan_folder", {"path": str(folder.resolve())}, timeout=60)
        assert result["activeSource"]["mountRoot"] == str(folder.resolve()), result["activeSource"]
        # La UI no se actualiza sola: se pulsa el botón real "Actualizar".
        self.wait_button("Actualizar", exact=True)
        self.wait_body(str(folder.resolve()))
        self.wait_idle()

    def dock_report(self) -> str:
        return (
            self.wd.execute(
                "return document.querySelector('[data-testid=\"dock-report\"]')?.innerText || '';"
            )
            or ""
        )

    def selection_text(self) -> str:
        return (
            self.wd.execute(
                "return document.querySelector('.selection-bar')?.innerText || '';"
            )
            or ""
        )

    def camera_file_names(self) -> list[str]:
        return (
            self.wd.execute(
                "return [...document.querySelectorAll('.capture-list .file-name')].map(e => e.textContent.trim());"
            )
            or []
        )

    def library_names(self) -> list[str]:
        return (
            self.wd.execute(
                "return [...document.querySelectorAll('.library-list .lib-head strong')].map(e => e.textContent.trim());"
            )
            or []
        )

    def camera_captures(self) -> int:
        return self.wd.execute("return document.querySelectorAll('.capture-list .capture').length;") or 0

    def open_cleanup_modal(self, pending_button_text: str):
        self.wait_button(pending_button_text, exact=True)
        self.wait_until(
            "modal de limpieza abierto con foco",
            lambda: self.wd.execute(
                """
                const modal = document.querySelector('.modal[role="dialog"]');
                if (!modal || document.activeElement !== modal) return false;
                const rect = modal.getBoundingClientRect();
                const top = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
                return Boolean(top && modal.contains(top) && rect.width > 300 && rect.height > 200);
                """
            ),
        )

    def close_modal_with_escape(self):
        self.wd.execute(
            """
            window.dispatchEvent(new KeyboardEvent('keydown', {key: 'Escape', bubbles: true}));
            return true;
            """
        )
        self.wait_until(
            "modal cerrado con Escape",
            lambda: not self.wd.execute("return Boolean(document.querySelector('.modal[role=\"dialog\"]'));"),
        )

    def click_confirm_cleanup(self):
        self.wait_button("Confirmar limpieza", exact=True)
        self.wait_button_absent("Confirmar limpieza", exact=True)

    def wait_cancel_button_visible(self, label: str) -> float:
        """Espera el botón en el dock y comprueba que sigue visible con scroll al final."""
        started = time.time()
        xpath = self.button_xpath(label, exact=True)

        def ready():
            return self.wd.execute(
                """
                const el = document.evaluate(arguments[0], document, null,
                  XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
                if (!el || el.disabled) return false;
                const dock = document.querySelector('[data-testid="dock"]');
                if (!dock) return false;
                if (getComputedStyle(dock).position !== 'sticky') return false;
                window.scrollTo(0, document.documentElement.scrollHeight);
                const rect = el.getBoundingClientRect();
                return rect.top >= 0 && rect.bottom <= window.innerHeight && rect.width > 0;
                """,
                [xpath],
            )

        self.wait_until(f"botón {label!r} visible en dock sticky", ready, timeout=20, interval=0.05)
        return time.time() - started

    def shot(self, name: str):
        """Captura opcional de revisión visual (DJI_E2E_SCREENSHOTS=directorio)."""
        target_dir = os.environ.get("DJI_E2E_SCREENSHOTS")
        if not target_dir:
            return
        directory = Path(target_dir)
        directory.mkdir(parents=True, exist_ok=True)
        time.sleep(0.2)
        (directory / f"{name}.png").write_bytes(self.wd.screenshot_png())

    def click_cancel_button(self, label: str):
        # Vuelve a comprobar visibilidad (dock sticky) y clickea.
        self.wait_cancel_button_visible(label)
        self.click_xpath(self.button_xpath(label, exact=True), f"botón {label!r}")

    # ---------- test ----------

    def run(self):
        self.setup()
        cam_ro = self.workdir / "cam_ro"
        cam_rw = self.workdir / "cam_rw"
        cam_cancel = self.workdir / "cam_cancel"
        cam_lc = self.workdir / "cam_lc"
        lib_root = self.workdir / "Imágenes" / "dji-data-manager"

        # ---------- Fase A: copia en carpeta no escribible => limpieza pendiente ----------
        self.wait_body("Elegir carpeta de la cámara", timeout=20)
        volumes = self.wd.invoke("list_volumes")
        assert isinstance(volumes, list), volumes
        self.shot("01-inicio")
        self.wait_body("Volúmenes USB removibles detectados")
        self.wait_body(str(lib_root))
        self.wait_body("/data/dji-data-manager/library", absent=True, timeout=2)
        ro_rel = "DCIM/DJI_001/DJI_20261120080000_0001_D.JPG"
        ro_bytes = b"foto-pendiente"
        ro_path = write_file(cam_ro, ro_rel, ro_bytes)
        ro_dir = ro_path.parent
        ro_dir.chmod(0o555)

        self.scan_folder_external(cam_ro)
        self.wait_body("DJI_20261120080000_0001_D.JPG")
        # La carpeta es rw para el proceso (no es un montaje ro), aunque el
        # subdirectorio DCIM/DJI_001 no permita unlink: el estado debe decir "Con escritura".
        self.wait_body("Con escritura")

        # Fixture Fase B (se escribe ahora, se escanea después).
        write_file(cam_rw, JPG1, b"jpeg-main")
        write_file(cam_rw, DNG1, b"dng-main-data")
        write_file(cam_rw, MP4_1, b"mp4-main-video")
        write_file(cam_rw, LRF1, b"lrf-proxy")
        write_file(cam_rw, ORPHAN_LRF, b"orphan-lrf")
        write_file(cam_rw, EXTRA_JPG, b"extra-unselected")
        for rel in (PANO_A, PANO_B):
            path = write_file(cam_rw, rel, f"pano-{rel.split('/')[-2]}-data".encode())
            os.utime(path, (PANO_EPOCH, PANO_EPOCH))
        write_file(cam_rw, "MISC/THM/thumb.THM", b"thm")
        write_file(cam_rw, "rclone_log_packages", b"root-log")
        write_file(cam_rw, "DCIM/OTRA/ajeno.JPG", b"ajeno")

        self.toggle_file(ro_rel)
        self.wait_until("1 seleccionado en la barra", lambda: "1 seleccionado" in self.selection_text())
        self.wait_button("Copiar, verificar y limpiar (1)", exact=True)
        self.wait_db(
            "fase A: copia verificada y tag asignado",
            "SELECT COUNT(*) FROM object_tags",
            predicate=lambda rows: rows and rows[0][0] == 1,
        )
        self.wait_idle()
        report = self.dock_report()
        assert "Copia terminada: 1 copiados" in report, report
        assert "Limpieza de cámara terminada: 0 borrados" in report, report
        self.wait_body("Limpiar cámara (1 pendientes)")

        assert ro_path.exists(), "el archivo debe seguir en cámara tras fallar el unlink"
        pending = self.db_query(
            "SELECT COUNT(*) FROM object_tags t JOIN objects o ON o.id = t.object_id "
            "WHERE o.location='camera' AND o.state='present'"
        )[0][0]
        assert pending == 1, f"tags pendientes esperados=1, real={pending}"
        ro_backup = lib_root / "OsmoPocket4/2026/2026-11/DJI_001/DJI_20261120080000_0001_D.JPG"
        assert ro_backup.read_bytes() == ro_bytes, "backup local de fase A incorrecto"
        assert len(regular_files(lib_root)) == 1
        assert self.wd.execute(
            "return document.querySelector('[data-testid=\"stat-pending\"]')?.textContent.trim();"
        ) == "1"

        # Modal accesible: Escape cierra sin borrar; reabrir y confirmar.
        ro_dir.chmod(0o755)
        self.open_cleanup_modal("Limpiar cámara (1 pendientes)")
        self.shot("05-modal-limpieza")
        modal_text = self.wd.execute(
            "return document.querySelector('.modal[role=\"dialog\"]')?.innerText || '';"
        )
        assert "Confirmar limpieza" in modal_text and "secure-delete" in modal_text, modal_text
        assert ro_path.exists(), "antes de confirmar no se debe borrar nada"
        self.close_modal_with_escape()
        assert ro_path.exists(), "Escape no debe borrar nada"
        self.open_cleanup_modal("Limpiar cámara (1 pendientes)")
        self.click_confirm_cleanup()
        self.wait_until(
            "fase A limpiada en DB",
            lambda: self.db_query(
                "SELECT COUNT(*) FROM objects WHERE kind='jpeg' AND location='camera' AND state='deleted'"
            )[0][0]
            == 1,
        )
        self.wait_idle()
        self.wait_body("Limpieza terminada: 1 borrados")
        assert not ro_path.exists(), "el JPG de fase A debía borrarse de la cámara"
        assert ro_backup.exists(), "la copia local no se borra en MVP1"
        self.wait_button_absent("Limpiar cámara", exact=False)

        # ---------- Fase B: copia + limpieza automática ----------
        self.scan_folder_external(cam_rw)
        self.wait_body("DJI_20261126092503_0001_D.JPG")
        self.wait_body("PANO_0001.JPG")
        self.wait_until("6 capturas del fixture rw", lambda: self.camera_captures() == 6)
        expected_names = sorted(
            rel.rsplit("/", 1)[-1]
            for rel in (JPG1, DNG1, MP4_1, LRF1, ORPHAN_LRF, EXTRA_JPG, PANO_A, PANO_B)
        )
        assert sorted(self.camera_file_names()) == expected_names, self.camera_file_names()
        self.wait_body("proxy LRF · no se copia", timeout=3)

        # Selección por captura: marcar la captura del JPG (JPG+DNG) y desmarcarla.
        self.toggle_by_aria("Seleccionar captura DJI_001/DJI_20261126092503_0001_D")
        self.wait_until("captura completa seleccionada", lambda: "2 seleccionados" in self.selection_text())
        self.toggle_by_aria("Seleccionar captura DJI_001/DJI_20261126092503_0001_D")
        self.wait_until("captura deseleccionada", lambda: "0 seleccionados" in self.selection_text())

        # Selección parcial: JPG, MP4, panoramas (DNG y extra quedan sin copiar).
        for rel in (JPG1, MP4_1, PANO_A, PANO_B):
            self.toggle_file(rel)
        self.wait_until("4 seleccionados en la barra", lambda: "4 seleccionados" in self.selection_text())
        self.wait_button("Copiar, verificar y limpiar (4)", exact=True)
        self.wait_db(
            "fase B: 5 tags nuevos y 5 borrados de cámara",
            "SELECT (SELECT COUNT(*) FROM object_tags), (SELECT COUNT(*) FROM objects WHERE location='camera' AND state='deleted')",
            predicate=lambda rows: rows and rows[0] == (6, 6),
            timeout=60,
        )
        self.wait_idle()
        report = self.dock_report()
        assert "Copia terminada: 4 copiados" in report, report
        assert "Limpieza de cámara terminada: 5 borrados" in report, report

        for rel in (JPG1, MP4_1, LRF1, PANO_A, PANO_B):
            assert not (cam_rw / rel).exists(), f"{rel} tenía tag y debía borrarse de la cámara"
        for rel in (DNG1, EXTRA_JPG, ORPHAN_LRF, "MISC/THM/thumb.THM", "rclone_log_packages", "DCIM/OTRA/ajeno.JPG"):
            assert (cam_rw / rel).exists(), f"{rel} no debía tocarse"

        pano_dt = datetime.fromtimestamp(PANO_EPOCH)
        new_backups = {
            lib_root / "OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092503_0001_D.JPG": b"jpeg-main",
            lib_root / "OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092504_0002_D.MP4": b"mp4-main-video",
            lib_root / f"OsmoPocket4/{pano_dt:%Y}/{pano_dt:%Y-%m}-PANORAMA/001_0010/PANO_0001.JPG": b"pano-001_0010-data",
            lib_root / f"OsmoPocket4/{pano_dt:%Y}/{pano_dt:%Y-%m}-PANORAMA/001_0011/PANO_0001.JPG": b"pano-001_0011-data",
        }
        for path, data in new_backups.items():
            assert path.exists(), f"falta backup {path}"
            assert path.read_bytes() == data, f"contenido incorrecto en {path}"
        assert len(regular_files(lib_root)) == 5
        assert not any(p.suffix.upper() == ".LRF" for p in regular_files(lib_root))

        names_after = self.camera_file_names()
        assert sorted(names_after) == sorted(
            [
                "DJI_20261126092503_0001_D.DNG",
                "DJI_20261126092506_0004_D.JPG",
                "DJI_20261126092505_0003_D.LRF",
            ]
        ), names_after
        self.wait_until("3 capturas restantes", lambda: self.camera_captures() == 3)
        assert len(self.library_names()) == 5

        # Copiar DNG individualmente => se limpia solo el DNG.
        self.toggle_file(DNG1)
        self.wait_until("1 seleccionado DNG", lambda: "1 seleccionado" in self.selection_text() and "2 seleccionad" not in self.selection_text())
        self.wait_button("Copiar, verificar y limpiar (1)", exact=True)
        self.wait_db(
            "DNG copiado y borrado",
            "SELECT (SELECT COUNT(*) FROM object_tags), (SELECT COUNT(*) FROM objects WHERE location='camera' AND state='deleted')",
            predicate=lambda rows: rows and rows[0] == (7, 7),
            timeout=30,
        )
        self.wait_idle()
        assert not (cam_rw / DNG1).exists()
        assert (cam_rw / EXTRA_JPG).exists()
        assert (
            lib_root / "OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092503_0001_D.DNG"
        ).read_bytes() == b"dng-main-data"
        assert len(regular_files(lib_root)) == 6

        # Copiar el JPG extra => queda solo el LRF huérfano.
        self.toggle_file(EXTRA_JPG)
        self.wait_button("Copiar, verificar y limpiar (1)", exact=True)
        self.wait_db(
            "extra copiado y borrado",
            "SELECT (SELECT COUNT(*) FROM object_tags), (SELECT COUNT(*) FROM objects WHERE location='camera' AND state='deleted')",
            predicate=lambda rows: rows and rows[0] == (8, 8),
            timeout=30,
        )
        self.wait_idle()
        assert not (cam_rw / EXTRA_JPG).exists()
        assert (cam_rw / ORPHAN_LRF).exists(), "el LRF huérfano nunca se toca"
        assert (
            lib_root / "OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092506_0004_D.JPG"
        ).read_bytes() == b"extra-unselected"
        assert len(regular_files(lib_root)) == 7
        for rel in ("MISC/THM/thumb.THM", "rclone_log_packages", "DCIM/OTRA/ajeno.JPG", ORPHAN_LRF):
            assert (cam_rw / rel).exists(), f"{rel} no debía tocarse"

        names_final = self.camera_file_names()
        assert names_final == ["DJI_20261126092505_0003_D.LRF"], names_final
        self.wait_until("1 sola captura final (LRF huérfano)", lambda: self.camera_captures() == 1)
        self.wait_button_absent("Limpiar cámara", exact=False)
        body = self.wd.body_text()
        assert "Pendientes de limpiar\n0" in body, "pendientes debería ser 0"
        assert len(self.library_names()) == 7

        # Stats del dock (idle).
        stat_freed = self.wd.execute(
            "return document.querySelector('[data-testid=\"stat-freed\"]')?.textContent.trim();"
        )
        stat_pending = self.wd.execute(
            "return document.querySelector('[data-testid=\"stat-pending\"]')?.textContent.trim();"
        )
        stat_library = self.wd.execute(
            "return document.querySelector('[data-testid=\"stat-library\"]')?.textContent.trim();"
        )
        assert stat_freed == "111 B", stat_freed
        assert stat_pending == "0", stat_pending
        assert stat_library == "102 B", stat_library
        self.shot("02-biblioteca")

        stats = self.db_query(
            """
            SELECT
              (SELECT COUNT(*) FROM object_tags),
              (SELECT COUNT(*) FROM object_tags t JOIN objects o ON o.id=t.object_id
                 WHERE o.location='camera' AND o.state='present'),
              (SELECT COUNT(*) FROM objects WHERE location='local' AND state='present'),
              (SELECT COALESCE(SUM(bytes),0) FROM events WHERE kind='cleanup_deleted'),
              (SELECT COUNT(*) FROM events WHERE kind='cleanup_failed')
            """
        )[0]
        assert stats == (8, 0, 7, 111, 1), f"stats DB inesperados: {stats}"
        backups = regular_files(lib_root)
        assert sum(p.stat().st_size for p in backups) == 102, "tamaño total de backups inesperado"
        for backup in backups:
            rel = backup.relative_to(lib_root).as_posix()
            assert rel.startswith("OsmoPocket4/"), f"backup fuera de OsmoPocket4: {rel}"

        # ---------- Biblioteca: pestaña, búsqueda y filtro por tipo ----------
        assert len(self.library_names()) == 7
        self.wd.execute(
            """
            const input = document.querySelector('.search-field input');
            const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
            setter.call(input, 'PANO_0001');
            input.dispatchEvent(new Event('input', {bubbles: true}));
            """
        )
        self.wait_until("búsqueda filtra a 2 panoramas", lambda: len(self.library_names()) == 2)
        self.wait_button("MP4", exact=True)
        self.wait_until("filtro MP4 sin resultados", lambda: len(self.library_names()) == 0)
        self.wd.execute(
            """
            const input = document.querySelector('.search-field input');
            const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
            setter.call(input, '');
            input.dispatchEvent(new Event('input', {bubbles: true}));
            """
        )
        self.wait_until("filtro MP4 deja 1 archivo", lambda: len(self.library_names()) == 1)
        self.wait_button("Todos", exact=True)
        self.wait_until("biblioteca completa de nuevo", lambda: len(self.library_names()) == 7)

        # ---------- Actividad / Rendimiento / log visible ----------
        self.wait_button("Actividad", exact=True)
        self.wait_body("Tags secure-delete totales")
        self.wait_button("Rendimiento", exact=True)
        self.wait_until(
            "panel de rendimiento visible",
            lambda: self.wd.execute(
                "return Boolean(document.querySelector('[data-testid=\"perf-panel\"]'));"
            ),
        )
        self.wait_body("Fases")
        self.wait_body("Ítems más lentos")
        perf_text = self.wd.execute(
            "return document.querySelector('[data-testid=\"perf-panel\"]')?.innerText || '';"
        )
        assert "Limpieza #" in perf_text, perf_text[:200]
        assert "Revalidar" in perf_text and "Registrar" in perf_text
        # Cambiar el selector al último job de copia y verificar fases de copia.
        changed = self.wd.execute(
            """
            const sel = document.querySelector('.perf-select select');
            if (!sel) return null;
            const opt = [...sel.options].find(o => o.textContent.trim().startsWith('Copia #'));
            if (!opt) return null;
            sel.value = opt.value;
            sel.dispatchEvent(new Event('change', {bubbles: true}));
            return opt.textContent.trim();
            """
        )
        if changed:
            self.wait_until(
                "rendimiento de copia",
                lambda: "Copia #" in str(
                    self.wd.execute(
                        "return document.querySelector('[data-testid=\"perf-panel\"] h3')?.innerText || '';"
                    )
                ),
            )
            copy_perf = self.wd.execute(
                "return document.querySelector('[data-testid=\"perf-panel\"]')?.innerText || '';"
            )
            assert "Relectura BLAKE3" in copy_perf and "Publicar" in copy_perf, copy_perf[:400]
            assert "Sin enlace USB (carpeta local)" in copy_perf, copy_perf[:400]

        logs_dir = self.state_home / "dji-data-manager" / "logs"
        logs_file = logs_dir / f"{datetime.now():%Y-%m-%d}.jsonl"
        logs_path_ui = self.wd.execute(
            "return document.querySelector('[data-testid=\"logs-path\"]')?.textContent.trim() || '';"
        )
        assert logs_path_ui == str(logs_file), (logs_path_ui, str(logs_file))
        assert logs_file.exists(), f"no existe log {logs_file}"
        log_events = []
        for line in logs_file.read_text(encoding="utf-8").splitlines():
            record = json.loads(line)
            assert "ts" in record and "event" in record, record
            log_events.append(record)
        names = [e["event"] for e in log_events]
        for needed in ("scan_finished", "job_started", "item_finished", "job_finished"):
            assert needed in names, f"falta evento {needed} en JSONL"
        copy_finished = [e for e in log_events if e["event"] == "job_finished" and e.get("kind") == "copy"]
        assert copy_finished and copy_finished[-1]["metrics"]["phasesMs"]["verify"] >= 0
        # No debe haber un registro por chunk: mucho menos que bytes/16MiB.
        assert len([n for n in names if n == "item_finished"]) < 100, "demasiados item_finished"

        self.shot("03-rendimiento")

        # ---------- Cancelar copia grande desde el dock sticky ----------
        big_size = 1536 * 1024 * 1024
        big_rels = [
            "DCIM/DJI_002/DJI_20261127090001_0001_D.JPG",
            "DCIM/DJI_002/DJI_20261127090002_0002_D.DNG",
            "DCIM/DJI_002/DJI_20261127090003_0003_D.MP4",
        ]
        for rel in big_rels:
            write_sparse(cam_cancel, rel, big_size)
        self.scan_folder_external(cam_cancel)
        self.wait_until("3 capturas grandes", lambda: self.camera_captures() == 3)
        self.wait_button("Seleccionar todo (3)", exact=True)
        self.wait_until("3 grandes seleccionados", lambda: "3 seleccionados" in self.selection_text())
        started = time.time()
        self.wait_button("Copiar, verificar y limpiar (3)", exact=True)
        self.wait_cancel_button_visible("Cancelar copia")
        self.wait_until(
            "velocidad viva en el dock",
            lambda: "iB/s" in str(
                self.wd.execute(
                    "return document.querySelector('.dock-progress-top')?.innerText || '';"
                )
            ),
            timeout=10,
        )
        self.shot("04-copia-en-curso")
        progress = self.wd.invoke("get_progress")
        assert progress.get("operation") and progress["operation"]["cancelable"], progress
        old_token = progress["operation"]["token"]
        # Asegura que el botón siga visible aunque la página esté scrolleada al final.
        self.wd.execute("window.scrollTo(0, document.documentElement.scrollHeight); return true;")
        assert self.wd.execute(
            """
            const el = document.querySelector('[data-testid="cancel-operation"]');
            if (!el) return false;
            const r = el.getBoundingClientRect();
            return r.top >= 0 && r.bottom <= window.innerHeight && !el.disabled;
            """
        ), "el botón Cancelar copia no quedó visible en viewport con scroll al final"
        self.click_cancel_button("Cancelar copia")
        self.wait_body("Copia cancelada", timeout=30)
        self.wait_idle()
        elapsed_cancel = time.time() - started
        report = self.dock_report()
        assert "Copia cancelada" in report, report
        assert "no se ejecutó la limpieza" in report, report
        latest = self.db_query(
            "SELECT id, state, result FROM jobs WHERE type='copy' ORDER BY id DESC LIMIT 1"
        )[0]
        assert latest[1] == "cancelled", latest
        result = json.loads(latest[2])
        assert result["copied"] == 0, f"la copia debía cancelarse antes del primer publish: {result}"
        items = self.db_query(
            "SELECT state FROM job_items WHERE job_id=? ORDER BY id", (latest[0],)
        )
        assert items and all(row[0] == "cancelled" for row in items), items
        assert self.db_query("SELECT COUNT(*) FROM object_tags")[0][0] == 8
        assert self.db_query(
            "SELECT COUNT(*) FROM objects WHERE location='camera' AND state='deleted'"
        )[0][0] == 8
        for rel in big_rels:
            assert (cam_cancel / rel).exists(), f"{rel} debe seguir en cámara"
        assert len(regular_files(lib_root)) == 7, "la copia cancelada no debe publicar archivos"
        assert no_temp_files(lib_root), "no deben quedar temporales .part"
        assert not self.wd.execute(
            "return Boolean(document.querySelector('[data-testid=\"cancel-operation\"]'));"
        )
        # Token viejo: ya no corresponde a ninguna operación, debe rechazarse sin efectos.
        stale = self.wd.invoke("cancel_operation", {"token": old_token})
        assert stale.get("accepted") is False, stale
        assert self.db_query("SELECT COUNT(*) FROM object_tags")[0][0] == 8
        # Eventos de auditoría de cancelación.
        assert self.db_query("SELECT COUNT(*) FROM events WHERE kind='cancel_requested'")[0][0] >= 1
        assert self.db_query("SELECT COUNT(*) FROM events WHERE kind='cancel_acknowledged'")[0][0] >= 1
        print(f"  cancelación de copia: UI+dock en {elapsed_cancel:.2f} s, sin tags ni temporales")

        # ---------- Cancelar limpieza desde el dock y reintentar ----------
        lc_dir_rel = "DCIM/DJI_004"
        lc_size = 256 * 1024 * 1024
        lc_count = 6
        lc_rels = []
        for index in range(1, lc_count + 1):
            rel = f"{lc_dir_rel}/DJI_202611270910{index:02d}_{index:04d}_D.MP4"
            write_sparse(cam_lc, rel, lc_size)
            lc_rels.append(rel)
        lc_dir = cam_lc / lc_dir_rel
        lc_dir.chmod(0o555)
        try:
            self.scan_folder_external(cam_lc)
            self.wait_until("6 capturas pendientes de prueba", lambda: self.camera_captures() == lc_count)
            self.wait_button(f"Seleccionar todo ({lc_count})", exact=True)
            self.wait_button(f"Copiar, verificar y limpiar ({lc_count})", exact=True)
            self.wait_db(
                "tags de limpieza pendientes por directorio sin permiso",
                "SELECT COUNT(*) FROM object_tags",
                predicate=lambda rows: rows and rows[0][0] == 8 + lc_count,
                timeout=90,
            )
            self.wait_idle(timeout=90)
            self.wait_button(f"Limpiar cámara ({lc_count} pendientes)", exact=True)
            assert all((cam_lc / rel).exists() for rel in lc_rels)
        finally:
            lc_dir.chmod(0o755)

        self.open_cleanup_modal(f"Limpiar cámara ({lc_count} pendientes)")
        self.click_confirm_cleanup()
        self.click_cancel_button("Cancelar limpieza")
        self.wait_body("Limpieza cancelada", timeout=30)
        self.wait_idle()
        report = self.dock_report()
        assert "Limpieza cancelada" in report, report
        latest_cleanup = self.db_query(
            "SELECT id, state, result FROM jobs WHERE type='cleanup' ORDER BY id DESC LIMIT 1"
        )[0]
        assert latest_cleanup[1] == "cancelled", latest_cleanup
        cleanup_result = json.loads(latest_cleanup[2])
        assert cleanup_result["deleted"] < lc_count, f"la limpieza debía cancelarse antes del final: {cleanup_result}"
        remaining_files = [rel for rel in lc_rels if (cam_lc / rel).exists()]
        assert len(remaining_files) == lc_count - cleanup_result["deleted"], (
            cleanup_result,
            remaining_files,
        )
        assert remaining_files, "debe quedar al menos un archivo pendiente"
        pending_now = self.db_query(
            "SELECT COUNT(*) FROM object_tags t JOIN objects o ON o.id=t.object_id "
            "WHERE o.location='camera' AND o.state='present'"
        )[0][0]
        assert pending_now == len(remaining_files), (pending_now, remaining_files)
        self.wait_idle()

        self.shot("06-limpieza-cancelada")

        # Reintento desde el dock: limpia exactamente lo pendiente.
        self.wait_button(f"Limpiar cámara ({pending_now} pendientes)", exact=True)
        self.open_cleanup_modal(f"Limpiar cámara ({pending_now} pendientes)")
        self.click_confirm_cleanup()
        self.wait_db(
            "reintento limpia todo lo pendiente",
            "SELECT COUNT(*) FROM object_tags t JOIN objects o ON o.id=t.object_id "
            "WHERE o.location='camera' AND o.state='present'",
            predicate=lambda rows: rows and rows[0][0] == 0,
            timeout=60,
        )
        self.wait_idle()
        for rel in lc_rels:
            assert not (cam_lc / rel).exists(), f"{rel} debía borrarse en el reintento"
        self.wait_button_absent("Limpiar cámara", exact=False)
        total_tags = self.db_query("SELECT COUNT(*) FROM object_tags")[0][0]
        assert total_tags == 8 + lc_count, total_tags
        freed = self.db_query("SELECT COALESCE(SUM(bytes),0) FROM events WHERE kind='cleanup_deleted'")[0][0]
        assert freed == 111 + lc_count * lc_size, freed
        cleanup_cancelled_ack = self.db_query(
            "SELECT COUNT(*) FROM events WHERE kind='cancel_acknowledged'"
        )[0][0]
        assert cleanup_cancelled_ack >= 2, cleanup_cancelled_ack
        assert (logs_file.exists() and any(
            json.loads(line).get("kind") == "cleanup" and json.loads(line).get("event") == "job_finished"
            and json.loads(line).get("state") == "cancelled"
            for line in logs_file.read_text(encoding="utf-8").splitlines()
        )), "el log JSONL debe registrar la limpieza cancelada"
        print(f"  cancelación de limpieza: quedaron {pending_now} pendientes y se limpiaron en reintento")

        # Cerrar la fuente de carpeta desde la UI.
        self.wait_button("Cerrar carpeta", exact=True)
        self.wait_body("Volúmenes USB removibles detectados")
        self.wait_body("Elegir carpeta de la cámara")

        backups = regular_files(lib_root)
        print("UI E2E OK")
        print(f"  workdir: {self.workdir}")
        print(f"  biblioteca: {len(backups)} archivos, {sum(p.stat().st_size for p in backups)} bytes")
        print(f"  tags: {total_tags} totales, 0 pendientes; liberados en cámara: {freed} bytes")
        print(f"  log JSONL: {logs_file} ({len(log_events)} eventos al momento de verificar)")


def main():
    parser = argparse.ArgumentParser(description="UI E2E real de DJI Data Manager")
    parser.add_argument("--binary", default=str(ROOT / "target/debug/dji-desktop"))
    parser.add_argument("--port", type=int, default=4455)
    args = parser.parse_args()
    test = UiE2E(Path(args.binary).resolve(), args.port)
    try:
        test.run()
    except Exception:
        test.dump_driver_log()
        raise
    finally:
        test.teardown()


if __name__ == "__main__":
    main()
