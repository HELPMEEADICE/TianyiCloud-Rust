"""Offline source metrics. Python 3.11+, tree-sitter 0.27.0, tree-sitter-rust 0.24.2."""
from collections import Counter
from pathlib import Path
import re
import tomllib

from tree_sitter import Language, Parser
import tree_sitter_rust


def nodes(node):
    yield node
    for child in node.named_children:
        yield from nodes(child)


def measure():
    parser = Parser(Language(tree_sitter_rust.language()))
    totals = Counter()
    blocks = Counter()
    files, functions = [], []
    # Limit the scope to workspaces declaring members as explicit paths.
    members = tomllib.loads(Path("Cargo.toml").read_text("utf8"))["workspace"]["members"]
    for member in sorted(members):
        root = Path(member)
        manifest = tomllib.loads((root / "Cargo.toml").read_text("utf8"))
        edges = sorted(set(manifest["dependencies"]) & {Path(m).name for m in members})
        print(root.name, "->", ", ".join(edges) or "-")
        for path in sorted(root.rglob("*.rs")):
            if path.relative_to(root).parts[0] not in {"src", "tests"}:
                continue
            data = path.read_bytes()
            tree = parser.parse(data)
            assert not tree.root_node.has_error, path
            lines = data.decode("utf8").splitlines()
            tests = set()
            if "tests" in path.parts or path.name == "tests.rs" or path.name.endswith("_tests.rs"):
                tests.update(range(len(lines)))
            for n in nodes(tree.root_node):
                if n.type != "attribute_item":
                    continue
                if re.fullmatch(rb"#\[(cfg\(test\)|(?:tokio::)?test(?:\(.*\))?)\]", n.text):
                    end = n.next_named_sibling
                    while end and end.type in {"attribute_item", "line_comment", "block_comment"}:
                        end = end.next_named_sibling
                    if end:
                        tests.update(range(n.start_point.row, end.end_point.row + 1))
            files.append((len(lines), path.as_posix()))
            totals["test_lines"] += len(tests)
            totals["production_lines"] += len(lines) - len(tests)
            totals["rust_files"] += 1
            for n in nodes(tree.root_node):
                if n.start_point.row in tests:
                    continue
                if n.type == "mod_item":
                    totals["module_declarations"] += 1
                if n.type == "function_item":
                    branch = sum(c.type in {"if_expression", "match_arm", "while_expression",
                                           "for_expression", "loop_expression"} for c in nodes(n))
                    functions.append((n.end_point.row - n.start_point.row + 1, branch,
                                      n.child_by_field_name("name").text.decode(), path.as_posix()))
            code = [s.strip() for i, s in enumerate(lines)
                    if i not in tests and s.strip() and not s.strip().startswith("//")]
            blocks.update(tuple(code[i:i+10]) for i in range(len(code)-9))
    print(dict(totals), "functions", len(functions))
    print("repeated 10-line windows", sum(v - 1 for v in blocks.values()))
    print("largest files", sorted(files, reverse=True)[:5])
    print("longest functions (lines, branches, name, file)", sorted(functions, reverse=True)[:5])


if __name__ == "__main__":
    measure()
