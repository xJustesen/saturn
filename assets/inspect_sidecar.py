"""Code inspection for saturn: definitions, references and docs from jedi.

Runs on the kernel's interpreter, so jedi sees the kernel's packages. Reads
one JSON request per line on stdin and writes one JSON reply per line. The
notebook's code cells are analysed as one module, cell after cell.
"""

import bisect
import json
import os
import sys

MODULE = "__saturn_notebook__.py"
MAX_SOURCE_LINES = 400


class Notebook:
    def __init__(self, jedi, req):
        self.indices = [c["index"] for c in req["cells"]]
        self.starts = []
        self.lines = []
        for cell in req["cells"]:
            self.starts.append(len(self.lines))
            self.lines.extend(python_lines(cell["source"]))
        self.path = os.path.join(req["dir"], MODULE)
        self.script = jedi.Script("\n".join(self.lines), path=self.path, project=jedi.Project(req["dir"]))
        at = self.starts[self.indices.index(req["cell"])]
        self.at = (at + req["row"] + 1, req["col"])

    def location(self, name):
        """Where `name` is defined: a cell of the notebook, or a file."""
        if name.module_path is None or name.line is None:
            return None
        row = name.line - 1
        if str(name.module_path) != self.path:
            return {"path": str(name.module_path), "row": row, "col": name.column, "text": name.get_line_code().strip()}
        k = bisect.bisect_right(self.starts, row) - 1
        return {"cell": self.indices[k], "row": row - self.starts[k], "col": name.column, "text": self.lines[row].strip()}

    def definitions(self):
        line, col = self.at
        return self.script.goto(line, col, follow_imports=True, follow_builtin_imports=True) or self.script.infer(line, col)

    def source(self, name):
        """The text of the definition of `name`."""
        start, end = name.get_definition_start_position(), name.get_definition_end_position()
        if start is None or end is None or name.module_path is None:
            return ""
        if str(name.module_path) == self.path:
            lines = self.lines
        else:
            with open(name.module_path, encoding="utf-8", errors="replace") as f:
                lines = f.read().split("\n")
        first = start[0] - 1
        return "\n".join(lines[first : min(end[0], first + MAX_SOURCE_LINES)])


def python_lines(source):
    """The lines of a cell, with IPython magics and shell escapes made inert."""
    lines = source.split("\n")
    if lines[0].startswith("%%"):
        return [""] * len(lines)
    out = []
    for line in lines:
        code = line.lstrip()
        if code.startswith(("%", "!")):
            line = line[: len(line) - len(code)] + "pass"
        out.append(line)
    return out


def handle(jedi, req):
    nb = Notebook(jedi, req)
    line, col = nb.at
    if req["op"] == "references":
        names = nb.script.get_references(line, col, scope="file")
        return {"locations": [loc for loc in map(nb.location, names) if loc]}
    names = nb.definitions()
    if req["op"] == "definition":
        return {"locations": [loc for loc in map(nb.location, names) if loc]}
    if not names:
        return {"peek": None}
    name = names[0]
    signatures = name.get_signatures()
    doc = name.docstring(raw=True)
    if not doc:
        doc = next((n.docstring(raw=True) for n in nb.script.infer(line, col)), "")
    return {
        "peek": {
            "title": signatures[0].to_string() if signatures else name.description,
            "doc": doc,
            "source": nb.source(name),
            "location": nb.location(name),
        }
    }


def main():
    try:
        import jedi
    except ImportError:
        print(json.dumps({"fatal": f"jedi is not installed for {sys.executable}"}), flush=True)
        return
    for line in sys.stdin:
        req = json.loads(line)
        try:
            reply = handle(jedi, req)
        except Exception as e:
            reply = {"error": f"{type(e).__name__}: {e}"}
        reply["id"] = req["id"]
        print(json.dumps(reply), flush=True)


main()
