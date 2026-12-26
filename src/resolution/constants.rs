//! Named values shared by the reference resolver.

/// A resolution below this confidence is not turned into an edge.
pub(super) const CONFIDENCE_FLOOR: f64 = 0.6;

/// Confidence of a winner picked by scoring among several same-named
/// candidates (`exact-match-scored` and the other `-scored` tags).
///
/// Kept below the exact strategies (0.85 and above) because scoring has no
/// type information for a receiver: on `serde_json` and `toml_edit` its winners
/// were right in 33% and 51% of the cases SCIP could judge (#1109).
pub(super) const SCORED_MATCH_CONFIDENCE: f64 = 0.65;

/// Confidence of a blocklisted common name bound to the one same-file
/// candidate (`same-file-blocklist`).
///
/// Measured at 5% and 7% precision before #1109 restricted it. It stays at the
/// scored level, above [`CONFIDENCE_FLOOR`], so the edges it keeps are not
/// dropped but rank below the exact strategies.
pub(super) const SAME_FILE_BLOCKLIST_CONFIDENCE: f64 = 0.65;

/// Receiver names that denote the object whose method is running.
///
/// A dotted call on one of these may be real recursion (`self.clear()` inside
/// `clear`); a call on any other receiver is a call on some other object.
pub(super) const SELF_RECEIVERS: &[&str] = &["self", "this", "Self", "cls", "base", "super"];

/// Leading `::` path segments that name a crate or module position rather
/// than a module, so they carry no evidence about the target's location.
pub(super) const RELATIVE_PATH_SEGMENTS: &[&str] = &["crate", "self", "super", "Self"];

/// File stems that stand for their directory (`foo/mod.rs` is module `foo`).
pub(super) const DIRECTORY_MODULE_STEMS: &[&str] = &["mod", "lib", "main", "index", "__init__"];

/// Rust path roots that name the standard library, whose items have no node
/// in a project graph.
pub(super) const RUST_EXTERNAL_ROOTS: &[&str] = &["std", "core", "alloc"];

/// How many enclosing nodes a scope check walks up from a candidate. Bounds
/// the walk on a malformed or cyclic parent chain; real nesting is shallow.
pub(super) const MAX_SCOPE_OWNER_DEPTH: usize = 16;

/// The receiver segment `Self` in a `Self::Name` path.
pub(super) const SELF_TYPE: &str = "Self";

/// `resolved_by` tag of a Go call resolved through its receiver's static type.
pub(super) const GO_TYPED: &str = "go-typed-receiver";

/// Maximum embedded-interface / type-alias traversal depth for Go typed
/// receivers to guard against cyclic declarations.
pub(super) const GO_MAX_EMBED_DEPTH: usize = 32;

/// `resolved_by` tag of a Swift call resolved through its receiver's inferred
/// static type or explicit type qualifier.
pub(super) const SWIFT_TYPED: &str = "swift-typed-receiver";

/// Maximum superclass/conformance chain depth walked for Swift typed receivers
/// to guard against malformed cyclic inheritance graphs (`CWE-674`).
pub(super) const SWIFT_MAX_INHERITANCE_DEPTH: usize = 16;

/// Standard Swift Package Manager (`SwiftPM`) target root directory names used for visibility scoping.
pub(super) const SWIFT_SPM_SOURCES_DIR: &str = "Sources";
pub(super) const SWIFT_SPM_TESTS_DIR: &str = "Tests";

/// The `SwiftPM` manifest file name that marks a package root.
pub(super) const SWIFT_PACKAGE_MANIFEST: &str = "Package.swift";

/// Swift standard-library and Foundation method names (`Sequence`,
/// `Collection`, `String`, `Dictionary`, `Set`, `Codable`, numeric and
/// `CustomStringConvertible` APIs) that must never resolve across unrelated
/// types when invoked on an untyped foreign receiver.
///
/// Only names whose usual meaning is that API belong here. Verbs that project
/// code commonly declares for its own types (`save`, `update`, `create`,
/// `register`, `reset`, `read`, `write`, `open`, `close`, `load`, `cancel`)
/// stay out: a call on an untyped receiver still resolves to them by name.
pub(super) const SWIFT_STDLIB_METHODS: &[&str] = &[
    "allSatisfy",
    "append",
    "compactMap",
    "compactMapValues",
    "contains",
    "debugDescription",
    "decode",
    "description",
    "dropFirst",
    "dropLast",
    "encode",
    "enumerated",
    "filter",
    "first",
    "firstIndex",
    "flatMap",
    "forEach",
    "formatted",
    "formUnion",
    "hasPrefix",
    "hasSuffix",
    "hash",
    "index",
    "insert",
    "intersection",
    "isEmpty",
    "joined",
    "last",
    "lastIndex",
    "lowercased",
    "map",
    "mapValues",
    "max",
    "merge",
    "min",
    "popLast",
    "prefix",
    "reduce",
    "remove",
    "removeAll",
    "removeFirst",
    "removeLast",
    "removeValue",
    "replacingOccurrences",
    "reserveCapacity",
    "reversed",
    "rounded",
    "shuffled",
    "sort",
    "sorted",
    "split",
    "starts",
    "subtracting",
    "suffix",
    "toggle",
    "trimmingCharacters",
    "union",
    "updateValue",
    "uppercased",
];

/// Directories that hold the top-level Python packages of a project whose
/// other code, such as its tests, lies beside them.
pub(super) const PYTHON_SOURCE_DIRS: &[&str] = &["src", "lib", "python"];

/// The top-level modules of the Python 3 standard library, from
/// `sys.stdlib_module_names` without the private ones. A project file with
/// one of these names is not what `import` finds, except beside the script.
pub(super) const PYTHON_STANDARD_MODULES: &[&str] = &[
    "abc",
    "annotationlib",
    "antigravity",
    "argparse",
    "array",
    "ast",
    "asyncio",
    "atexit",
    "base64",
    "bdb",
    "binascii",
    "bisect",
    "builtins",
    "bz2",
    "cProfile",
    "calendar",
    "cmath",
    "cmd",
    "code",
    "codecs",
    "codeop",
    "collections",
    "colorsys",
    "compileall",
    "compression",
    "concurrent",
    "configparser",
    "contextlib",
    "contextvars",
    "copy",
    "copyreg",
    "csv",
    "ctypes",
    "curses",
    "dataclasses",
    "datetime",
    "dbm",
    "decimal",
    "difflib",
    "dis",
    "doctest",
    "email",
    "encodings",
    "ensurepip",
    "enum",
    "errno",
    "faulthandler",
    "fcntl",
    "filecmp",
    "fileinput",
    "fnmatch",
    "fractions",
    "ftplib",
    "functools",
    "gc",
    "genericpath",
    "getopt",
    "getpass",
    "gettext",
    "glob",
    "graphlib",
    "grp",
    "gzip",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "http",
    "idlelib",
    "imaplib",
    "importlib",
    "inspect",
    "io",
    "ipaddress",
    "itertools",
    "json",
    "keyword",
    "linecache",
    "locale",
    "logging",
    "lzma",
    "mailbox",
    "marshal",
    "math",
    "mimetypes",
    "mmap",
    "modulefinder",
    "msvcrt",
    "multiprocessing",
    "netrc",
    "nt",
    "ntpath",
    "nturl2path",
    "numbers",
    "opcode",
    "operator",
    "optparse",
    "os",
    "pathlib",
    "pdb",
    "pickle",
    "pickletools",
    "pkgutil",
    "platform",
    "plistlib",
    "poplib",
    "posix",
    "posixpath",
    "pprint",
    "profile",
    "pstats",
    "pty",
    "pwd",
    "py_compile",
    "pyclbr",
    "pydoc",
    "pydoc_data",
    "pyexpat",
    "queue",
    "quopri",
    "random",
    "re",
    "readline",
    "reprlib",
    "resource",
    "rlcompleter",
    "runpy",
    "sched",
    "secrets",
    "select",
    "selectors",
    "shelve",
    "shlex",
    "shutil",
    "signal",
    "site",
    "smtplib",
    "socket",
    "socketserver",
    "sqlite3",
    "sre_compile",
    "sre_constants",
    "sre_parse",
    "ssl",
    "stat",
    "statistics",
    "string",
    "stringprep",
    "struct",
    "subprocess",
    "symtable",
    "sys",
    "sysconfig",
    "syslog",
    "tabnanny",
    "tarfile",
    "tempfile",
    "termios",
    "textwrap",
    "this",
    "threading",
    "time",
    "timeit",
    "tkinter",
    "token",
    "tokenize",
    "tomllib",
    "trace",
    "traceback",
    "tracemalloc",
    "tty",
    "turtle",
    "turtledemo",
    "types",
    "typing",
    "unicodedata",
    "unittest",
    "urllib",
    "uuid",
    "venv",
    "warnings",
    "wave",
    "weakref",
    "webbrowser",
    "winreg",
    "winsound",
    "wsgiref",
    "xml",
    "xmlrpc",
    "zipapp",
    "zipfile",
    "zipimport",
    "zlib",
    "zoneinfo",
];
