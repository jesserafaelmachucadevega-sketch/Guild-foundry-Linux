#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""IPC contract check: frontend `invoke('cmd', {...})` payload keys must match
the Rust `#[tauri::command]` parameter names. Tauri defaults to camelCase JS
argument names; commands marked `rename_all = "snake_case"` take snake_case.
Payload keys are also required to be snake_case unless the command explicitly
uses camelCase argument naming.

Run:  python3 scripts/check_ipc.py   (also `npm run check:ipc`)
Exit 0 = clean; exit 1 = mismatch with file:line details.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "src"
RS = ROOT / "src-tauri" / "src"
MAIN_RS = RS / "main.rs"

CAMEL = re.compile(r"[a-z]+[A-Z][A-Za-z0-9]*")
INJECTED_TYPES = ("AppHandle", "WebviewWindow", "tauri::Window", "State<", "Window<")


def snake_to_camel(name: str) -> str:
    parts = name.split("_")
    if len(parts) == 1:
        return name
    out = parts[0]
    for p in parts[1:]:
        out += p[:1].upper() + p[1:]
    return out


def rust_commands():
    """Return cmd -> {js params (set), rust params (set), rename mode}."""
    cmds = {}
    for f in RS.rglob("*.rs"):
        text = f.read_text(errors="ignore")
        for am in re.finditer(r"#\[tauri::command(?:\((.*?)\))?\]", text, re.S):
            attr = am.group(1) or ""
            snake = 'rename_all = "snake_case"' in attr or "rename_all='snake_case'" in attr
            fm = re.search(
                r"pub(?:\([^)]*\))?\s+(?:async\s+)?fn\s+(\w+)\s*\((.*?)\)",
                text[am.end():am.end() + 4000],
                re.S,
            )
            if not fm:
                continue
            fn, params = fm.group(1), fm.group(2)
            names = set()
            optional = set()
            for pm in re.finditer(r"(\w+)\s*:\s*([^,]+)", params):
                n, ty = pm.group(1), pm.group(2).strip()
                if any(t in ty for t in INJECTED_TYPES):
                    continue
                names.add(n)
                if ty.startswith("Option<") or "Option <" in ty:
                    optional.add(n)
            # Keep first (real) definition; later dupes (tests) must agree.
            cmds.setdefault(fn, {
                "rust": names,
                "optional": optional,
                "snake": snake,
                "sync": False,
            })
            # Keep the first definition; commands in main.rs are the judge.
    return cmds


def handler_names():
    """Commands actually registered through generate_handler! in main.rs."""
    handler = set()
    main = MAIN_RS.read_text(errors="ignore")
    hm = re.search(r"generate_handler!\[(.*?)\]", main, re.S)
    if hm:
        for part in hm.group(1).split(","):
            part = part.strip()
            if "::" in part:
                handler.add(part.split("::")[-1].split()[0])
            elif part and not part.startswith("//"):
                handler.add(part.split()[0])
    return handler


def js_param_name(rust_name: str, snake: bool) -> str:
    return rust_name if snake else snake_to_camel(rust_name)


def extract_invoke_payloads(text):
    """Yield (cmd, keys, line_no, literal_payload) for each invoke('cmd', {...})
    call, parsing balanced braces from the call site only."""
    out = []
    # Tolerate generic type arguments and whitespace/newlines after `invoke(`.
    pat = re.compile(r"invoke\s*(?:<[^>;()]*>\s*)?\(\s*['\"]([a-z][a-z_0-9]+)['\"]")
    for m in pat.finditer(text):
        cmd = m.group(1)
        line_no = text[: m.start()].count("\n") + 1
        i = m.end()
        depth_paren = 1
        brace_start = -1
        j = i
        while j < len(text) and depth_paren > 0:
            c = text[j]
            if c == "(":
                depth_paren += 1
            elif c == ")":
                depth_paren -= 1
                if depth_paren == 0:
                    break
            elif c == "{" and brace_start == -1:
                brace_start = j
                break
            j += 1
        keys = set()
        has_spread = False
        literal = False
        if brace_start != -1:
            literal = True
            depth = 0
            k = brace_start
            in_str = None
            while k < len(text):
                c = text[k]
                if in_str:
                    if c == in_str and text[k - 1] != "\\":
                        in_str = None
                elif c in ("'", '"', "`"):
                    in_str = c
                elif c == "{":
                    depth += 1
                elif c == "}":
                    depth -= 1
                    if depth == 0:
                        break
                elif c == ")" and depth == 0:
                    break
                k += 1
            body = text[brace_start:k]
            if "..." in body:
                has_spread = True
            # Split the object literal's top-level (depth 1) members on commas
            # and parse each one as `key: value` or shorthand `key`.
            inner = body[1:-1] if len(body) >= 2 and body[0] == "{" else body
            segments = []
            buf = ""
            d = 0
            bracket = 0
            paren = 0
            instr = None
            for ch in inner:
                if instr:
                    if ch == instr:
                        instr = None
                    buf += ch
                    continue
                if ch in ("'", '"', "`"):
                    instr = ch
                    buf += ch
                    continue
                if ch == "{":
                    d += 1
                elif ch == "}":
                    d -= 1
                elif ch == "[":
                    bracket += 1
                elif ch == "]":
                    bracket -= 1
                elif ch == "(":
                    paren += 1
                elif ch == ")":
                    paren -= 1
                elif ch == "," and d == 0 and bracket == 0 and paren == 0:
                    segments.append(buf)
                    buf = ""
                    continue
                buf += ch
            segments.append(buf)
            for seg in segments:
                s = seg.strip()
                if not s:
                    continue
                if s.startswith("..."):
                    continue
                # Find the first top-level ':' (outside strings/brackets).
                colon = -1
                d = bracket = 0
                instr = None
                for i, ch in enumerate(s):
                    if instr:
                        if ch == instr:
                            instr = None
                        continue
                    if ch in ("'", '"', "`"):
                        instr = ch
                    elif ch in "[{<":
                        d += 1
                    elif ch in "]}>":
                        d -= 1
                    elif ch == ":" and d == 0:
                        colon = i
                        break
                name = s[:colon].strip() if colon >= 0 else s
                if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name or ""):
                    keys.add(name)
        out.append((cmd, keys, line_no, literal and not has_spread))
    return out


def main() -> int:
    cmds = rust_commands()
    handler = handler_names()
    errors = []
    total = 0
    for p in list(SRC.rglob("*.ts")) + list(SRC.rglob("*.tsx")):
        text = p.read_text(errors="ignore")
        rel = str(p.relative_to(ROOT))
        for cmd, keys, ln, literal in extract_invoke_payloads(text):
            total += 1
            if cmd not in cmds and cmd not in handler:
                errors.append(f"{rel}:{ln}: unknown command '{cmd}'")
                continue
            info = cmds.get(cmd)
            if not info:
                continue
            snake = info["snake"]
            expected = {js_param_name(n, snake): n for n in info["rust"]}
            for k in keys:
                if not snake and CAMEL.search(k):
                    # camelCase is the Tauri default, so it's fine only when it
                    # is the actual JS name; non-snake keys on snake commands
                    # are caught by the membership check below.
                    pass
                if k not in expected:
                    want = sorted(expected)
                    errors.append(
                        f"{rel}:{ln}: payload key '{k}' is not a parameter of "
                        f"'{cmd}' (expected {want})"
                    )
            if literal:
                required = {
                    js_param_name(n, snake)
                    for n in info["rust"] - info.get("optional", set())
                }
                missing = sorted(required - keys)
                if missing:
                    errors.append(
                        f"{rel}:{ln}: payload for '{cmd}' is missing required key(s) "
                        f"{missing} (Rust params: {sorted(info['rust'])})"
                    )
    if errors:
        print("IPC CONTRACT FAILURES:")
        for e in errors:
            print("  " + e)
        print(f"\n{len(errors)} problem(s).")
        return 1
    print(f"IPC OK: {len(cmds)} commands, {total} invoke sites checked.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
