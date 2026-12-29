//! Swift files that older `tree-sitter-swift` releases parse as a single
//! error node, which leaves their declarations out of the index
//! (tokensave-dev/tokensave-cli#1550).
use tokensave_core::extraction::SwiftExtractor;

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
