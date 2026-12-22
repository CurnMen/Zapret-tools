#!/usr/bin/env python3
"""Генерирует JSON-RPC диспетчер команд аддона из функций с #[tauri::command].

Использование: python scripts/gen_dispatcher.py <папка src аддона> <файл dispatch.rs>
"""

import re
import sys
from pathlib import Path

COMMAND_RE = re.compile(
    r"^[ \t]*(?:pub(?:\([^)]*\))?\s+)?(async\s+)?fn\s+(\w+)\s*\(", re.MULTILINE
)


def split_args(text: str) -> list[str]:
    parts, depth, current = [], 0, []
    for i, ch in enumerate(text):
        if ch in "<([{":
            depth += 1
        elif ch in ">)]}":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append("".join(current))
            current = []
        else:
            current.append(ch)
    if "".join(current).strip():
        parts.append("".join(current))
    return [p.strip() for p in parts if p.strip()]


def matching_paren(text: str, start: int) -> int:
    depth = 0
    for i in range(start, len(text)):
        if text[i] == "(":
            depth += 1
        elif text[i] == ")":
            depth -= 1
            if depth == 0:
                return i
    raise ValueError("unbalanced parens")


def camel(name: str) -> str:
    parts = name.split("_")
    return parts[0] + "".join(p[:1].upper() + p[1:] for p in parts[1:])


def parse_file(path: Path, module: str):
    text = path.read_text(encoding="utf-8")
    # Команды объявлены до тестов; тестовые модули не трогаем.
    test_marker = re.search(r"^#\[cfg\(test\)\]", text, re.MULTILINE)
    scan_text = text[: test_marker.start()] if test_marker else text
    commands = []
    for match in re.finditer(r"^[ \t]*#\[tauri::command\]", scan_text, re.MULTILINE):
        tail = scan_text[match.end():]
        fn_match = COMMAND_RE.search(tail)
        if not fn_match:
            continue
        is_async = bool(fn_match.group(1))
        name = fn_match.group(2)
        paren_open = match.end() + fn_match.end() - 1
        paren_close = matching_paren(scan_text, paren_open)
        args_text = scan_text[paren_open + 1:paren_close].strip()
        # Возвращаемый тип: до открывающей фигурной скобки тела.
        brace = scan_text.find("{", paren_close)
        ret = scan_text[paren_close + 1:brace].strip()
        if ret.startswith("->"):
            ret = ret[2:].strip()
        else:
            ret = ""
        ret = " ".join(ret.split())
        args = []
        for raw in split_args(args_text):
            if ":" not in raw:
                continue
            arg_name, arg_type = raw.split(":", 1)
            args.append((arg_name.strip(), " ".join(arg_type.split())))
        commands.append(
            {
                "module": module,
                "name": name,
                "async": is_async,
                "args": args,
                "ret": ret,
            }
        )
    return commands


def render_arg(arg_name: str, arg_type: str) -> str:
    if "AppHandle" in arg_type:
        return "app.clone()"
    if "State<" in arg_type:
        inner = arg_type.split("State<", 1)[1]
        inner = inner.rsplit(">", 1)[0]
        parts = [part.strip() for part in inner.split(",")]
        if len(parts) > 1 and parts[0].startswith("'"):
            inner = ", ".join(parts[1:])
        return f"app.state::<{inner}>()"
    return (
        f"serde_json::from_value::<{arg_type}>(param(&params, \"{arg_name}\", \"{camel(arg_name)}\")?)"
        f".map_err(|err| format!(\"Параметр «{arg_name}»: {{err}}\"))?"
    )


def render_command(cmd: dict) -> str:
    path = f"crate::{cmd['module']}::{cmd['name']}" if cmd["module"] else f"crate::{cmd['name']}"
    call_args = ", ".join(render_arg(n, t) for n, t in cmd["args"])
    await_suffix = ".await" if cmd["async"] else ""
    lines = [f'        "{cmd["name"]}" => {{']
    call = f"{path}({call_args}){await_suffix}"
    if cmd["ret"].startswith("Result<"):
        lines.append(f"            match {call} {{")
        lines.append(
            "                Ok(value) => serde_json::to_value(value).map_err(|err| err.to_string()),"
        )
        lines.append("                Err(err) => Err(err.to_string()),")
        lines.append("            }")
    elif cmd["ret"] in ("()", ""):
        lines.append(f"            {call};")
        lines.append("            Ok(serde_json::Value::Null)")
    else:
        lines.append(f"            serde_json::to_value({call}).map_err(|err| err.to_string())")
    lines.append("        }")
    return "\n".join(lines)


def main():
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    src_dir = Path(sys.argv[1])
    out_file = Path(sys.argv[2])
    files = [("lib.rs", "")]
    files += [
        (p.name, p.stem)
        for p in sorted(src_dir.glob("*.rs"))
        if p.name not in ("lib.rs", "main.rs", "dispatch.rs")
    ]
    commands = []
    for filename, module in files:
        path = src_dir / filename
        if path.exists():
            commands.extend(parse_file(path, module))
    commands.sort(key=lambda c: c["name"])
    arms = "\n".join(render_command(c) for c in commands)
    imports = []
    if re.search(r"SwitcherState", arms):
        imports += ["use crate::SwitcherState;", "use std::sync::{Arc, Mutex};"]
    if re.search(r"Config", arms):
        imports.append("use crate::Config;")
    extra = ("\n".join(imports) + "\n\n") if imports else ""
    out = f'''//! Сгенерировано scripts/gen_dispatcher.py. Не править вручную.

use serde_json::Value;
use tauri::AppHandle;
#[allow(unused_imports)]
use super::*;

{extra}fn param(params: &Value, snake: &str, camel: &str) -> Result<Value, String> {{
    let map = params
        .as_object()
        .ok_or_else(|| "Параметры команды должны быть объектом".to_string())?;
    map.get(snake)
        .or_else(|| map.get(camel))
        .cloned()
        .ok_or_else(|| format!("Не передан параметр «{{snake}}»"))
}}

/// Выполняет команду аддона по имени.
pub async fn dispatch(app: AppHandle, method: &str, params: Value) -> Result<Value, String> {{
    match method {{
{arms}
        _ => Err(format!("Неизвестная команда аддона: {{method}}")),
    }}
}}

/// Будущее ответа для цикла запросов хаба.
pub fn dispatch_boxed(app: AppHandle, method: String, params: Value) -> tauri::BoxFuture {{
    Box::pin(async move {{ dispatch(app, &method, params).await }})
}}
'''
    out_file.write_text(out, encoding="utf-8", newline="\n")
    print(f"{out_file}: {len(commands)} commands")
    return 0


if __name__ == "__main__":
    sys.exit(main())
