//! Swift files that older `tree-sitter-swift` releases parse as a single
//! error node, which leaves their declarations out of the index
//! (tokensave-dev/tokensave-cli#1550).
use tokensave_core::extraction::SwiftExtractor;
use tokensave_core::types::NodeKind;

/// Names of the nodes extracted from `source`, without extraction errors.
fn extracted_names(source: &str) -> Vec<String> {
    let result = SwiftExtractor::extract_swift("Sources/Sample.swift", source);
    assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
    result.nodes.into_iter().map(|node| node.name).collect()
}

fn assert_extracted(source: &str, expected: &[&str]) {
    let names = extracted_names(source);
    for name in expected {
        assert!(
            names.iter().any(|found| found == name),
            "{name} is missing from {names:?}"
        );
    }
}

/// Reduced from SwiftNIO's `ParallelDirCopy.swift`. The root is an error node
/// with `tree-sitter-swift` 0.7.3.
#[test]
fn nested_task_group_loops_keep_the_file_declarations() {
    assert_extracted(
        r#"
extension FileSystem {
    func copyDirectoryParallel(
    ) async throws {
        let copyRequiredQueue = NIOAsyncSequenceProducer.makeSequence(
        )
        @Sendable func yield(_ contentsOf: [DirCopyItem]) {
        }
        _ = copyRequiredQueue.source.yield(
        )
        try await withThrowingTaskGroup(of: Void.self) { taskGroup in
            func onNextItem(_ item: DirCopyItem) -> Bool {
                switch item {
                case .endOfDir:
                    if from.type == .directory {
                    }
                    taskGroup.addTask {
                        try await copySelfAndEnqueueChildren(
                        )
                    }
                }
            }
            while inProgress <= maxConcurrentOperations {
                if let item = item {
                }
            }
            while let _ = try await taskGroup.next() {
                while keepConsuming {
                    if let item = item {
                    }
                }
            }
        }
    }
}
@available(macOS 10.15, iOS 13, tvOS 13, watchOS 6, *)
private struct NoBackPressureStrategy: NIOAsyncSequenceProducerBackPressureStrategy {
}
"#,
        &["copyDirectoryParallel", "NoBackPressureStrategy"],
    );
}

/// The root is an error node with `tree-sitter-swift` 0.7.4.
#[test]
fn conditional_fallthrough_keeps_the_file_declarations() {
    assert_extracted(
        r#"
func f(_ x: Any) -> Int {
    switch x {
    case _ as Int:
        #if os(Windows)
        fallthrough
        #else
        return 1
        #endif
    default:
        return 2
    }
}

class Later {}
"#,
        &["f", "Later"],
    );
}

/// Whether `source` yields a node of `kind` whose qualified name ends in `path`.
fn assert_member(source: &str, kind: NodeKind, path: &str) {
    let result = SwiftExtractor::extract_swift("Sources/Sample.swift", source);
    assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
    assert!(
        result
            .nodes
            .iter()
            .any(|node| node.kind == kind && node.qualified_name.ends_with(path)),
        "no {kind:?} {path} in {:?}",
        result
            .nodes
            .iter()
            .map(|node| (&node.kind, &node.qualified_name))
            .collect::<Vec<_>>()
    );
}

/// Reduced from SwiftNIO's `BSDSocketAPI.swift`. Types nested in an enum were
/// not visited. They were only found where a parse error moved them out of it.
#[test]
fn enum_keeps_a_nested_struct_after_a_conditional_typealias() {
    let source = r"
public enum NIOBSDSocket: Sendable {
    #if os(Windows)
    public typealias Handle = SOCKET
    #else
    public typealias Handle = CInt
    #endif
    public struct PipeHandle {
        public var input: Handle

        @inlinable
        public init(input: Handle) {
            self.input = input
        }
    }
}
";
    for (kind, path) in [
        (NodeKind::TypeAlias, "NIOBSDSocket::Handle"),
        (NodeKind::Struct, "NIOBSDSocket::PipeHandle"),
        (NodeKind::Field, "NIOBSDSocket::PipeHandle::input"),
        (NodeKind::Constructor, "NIOBSDSocket::PipeHandle::init"),
    ] {
        assert_member(source, kind, path);
    }
}

/// Reduced from SwiftNIO's `Syscall.swift`.
#[test]
fn enum_keeps_a_nested_struct_inside_a_conditional_block() {
    let source = r"
@_spi(Testing)
public enum Syscall: Sendable {
    #if canImport(Glibc) || canImport(Musl) || canImport(Bionic)
    @_spi(Testing)
    public static func rename(flags: RenameAtFlags) -> Result<Void, Errno> {
        system_renameat2(flags.rawValue)
    }

    @_spi(Testing)
    public struct RenameAtFlags: OptionSet {
        public var rawValue: CUnsignedInt

        public static var exclusive: Self {
            Self(rawValue: CNIOLinux_RENAME_NOREPLACE)
        }
    }
    #endif

    public static func link() {}
}
";
    for (kind, path) in [
        (NodeKind::Method, "Syscall::rename"),
        (NodeKind::Struct, "Syscall::RenameAtFlags"),
        (NodeKind::Field, "Syscall::RenameAtFlags::rawValue"),
        (NodeKind::Method, "Syscall::link"),
    ] {
        assert_member(source, kind, path);
    }
}
