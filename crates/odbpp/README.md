# odbpp

`odbpp` loads ODB++Design product models and checks them against the
ODB++Design 8.1 specification. It reads a model from a directory, a tar, gzip
tar, `.tar.Z`, or zip archive, finds the root by its `matrix/matrix` file,
looks names up case-insensitively, and decompresses UNIX `compress` (`.Z`)
members.

Validation covers the misc, matrix, step, layer, symbol, attribute, EDA,
component, netlist, and tool files, the standard symbol grammar, the system
attribute catalogue, and contour geometry: closure, winding, arcs, and
self-intersection. Each finding carries a stable code. Errors break a rule
the specification states as required; warnings break a recommendation or a
convention other readers rely on.

The `pcb odb validate <paths...>` command prints one line per rule and model,
or every finding with `--all`, and exits non-zero when a model has errors.

Run the tests with:

```bash
cargo test -p odbpp
```
