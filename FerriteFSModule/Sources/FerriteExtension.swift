// FerriteExtension — the FSKit app-extension entry point.
//
// ExtensionKit instantiates the class named in Info.plist (`NSExtensionPrincipalClass`) and asks it
// for its file system. Everything after that is FerriteFileSystem; this file exists so the plist has
// something to name.

import FSKit
import Foundation

/// The extension object. FSKit walks from here to `fileSystem`.
final class FerriteExtension: NSObject, UnaryFileSystemExtension {
    let fileSystem = FerriteFileSystem()

    override init() {
        super.init()
    }
}
