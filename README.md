# Java Extension for Zed

This extension adds support for Java and `.properties` files to [Zed](https://zed.dev). It uses the [Eclipse JDT Language Server](https://projects.eclipse.org/projects/eclipse.jdt.ls) (JDTLS for short) to provide completions, code-actions and diagnostics.

It also provides intelligence for Gradle build files via Microsoft's [Gradle Language Server](https://github.com/microsoft/vscode-gradle): plugin-aware completions, closures, and diagnostics for Groovy `.gradle` scripts, plus highlighting and build-evaluation diagnostics for Kotlin `.gradle.kts` scripts. See [Gradle Build Files](#gradle-build-files) below.

## Quick Start

Install the extension via Zeds extension manager. It should work out of the box for most people. However, there are some things to know:

- It is generally recommended to open projects with the Zed-project root at the Java project root folder (where you would commonly have your `pom.xml` or `build.gradle` file). The extension will automatically detect Maven and Gradle projects in subdirectories, but opening at the project root provides the best experience. If you're working with a non-standard project layout or encounter issues with classpath resolution, see [Advanced Configuration/JDTLS initialization Options](#advanced-configurationjdtls-initialization-options) for fine-tuning.

- By default the extension will download and run the latest official version of JDTLS for you. Recent JDTLS versions require Java version 25 or higher to be available on your system via either the `$JAVA_HOME` environment variable or as a `java(.exe)` executable on your `$PATH`. The `java_home` configuration option allows you to specify a **separate** JDK 25+ installation specifically for running JDTLS — this is useful when your system default Java is a lower version required by your project. Note that `java_home` is also passed as the `JAVA_HOME` environment variable to the JDTLS process; to configure runtimes for your project itself, use `initialization_options.settings.java.configuration.runtimes` (see [Configuring Project Runtimes](#configuring-project-runtimes) below).

- You can provide a **custom JDTLS binary** through one of these mechanisms (in priority order):
  1. The `jdtls_launcher` setting — specify an absolute path to a JDTLS launch script
  2. An executable named `jdtls` (or `jdtls.bat` on Windows) on your `$PATH`

  When either is found, the extension will skip downloading and launching a managed JDTLS instance and use the provided one instead.

- To support [Lombok](https://projectlombok.org/), the lombok-jar must be downloaded and registered as a Java-Agent when launching JDTLS. By default the extension automatically takes care of that, but in case you don't want that you can set the `lombok_support` configuration-option to `false`.

- The option to let the extension automatically download a JDK can be enabled by setting `jdk_auto_download` to `true`. When enabled, the extension will download [Amazon Corretto](https://aws.amazon.com/corretto/) (an OpenJDK distribution) if no valid `java_home` is provided or if the specified one does not meet the minimum version requirement (Java 25). User-provided JDKs that meet the minimum version requirement **always** take precedence.

Here is a common `settings.json` including the above mentioned configurations:

```jsonc
"lsp": {
 "jdtls": {
    "settings": {
      // Path to a JDK 25+ used to run JDTLS.
      // Also accepts the legacy key "java.home".
      "java_home": "/path/to/your/JDK25+",
      "lombok_support": true,
      "jdk_auto_download": false,

      // JVM heap size for JDTLS (maps to -Xms and -Xmx)
      // Accepts values like "512m", "1G", "4096m", etc.
      "min_memory": "1G",   // default: "1G"
      "max_memory": "2G",   // default: unset (no -Xmx limit)

      // Parent directory for JDTLS workspace data. The extension appends a
      // unique jdtls-<workspace-hash> directory for each worktree.
      "data_directory": "/path/to/jdtls-data",

      // Controls when to check for updates for managed components
      // - "always" (default): Check for the latest version at most once every 24 hours
      //   and reuse the last successfully resolved version between checks
      // - "once": Check for updates only if no local installation exists
      // - "never": Never check for updates, only use existing local installations (errors if missing)
      //
      // Note: Invalid values will default to "always"
      // If custom paths (below) are provided, check_updates is IGNORED for that component
      "check_updates": "always",
      
      // Use custom installations instead of managed downloads
      // When these are set, the extension will not download or manage these components
      "jdtls_launcher": "/path/to/your/jdt-language-server/bin/jdtls",
      "lombok_jar": "/path/to/your/lombok.jar",
      "java_debug_jar": "/path/to/your/com.microsoft.java.debug.plugin.jar",
      "lsp_proxy_path": "/path/to/your/jdtls-proxy"
    }
  }
}
```

`data_directory` must be an absolute parent directory. For example,
`"data_directory": "C:/Opt/zed-jdtls"` produces a workspace-specific path such
as `C:/Opt/zed-jdtls/jdtls-<workspace-hash>`. The setting applies to both the
extension-managed JDTLS and a JDTLS launcher selected through `jdtls_launcher`
or `PATH`. An invalid configured value prevents JDTLS from starting instead of
falling back to the default cache location. Changing it causes JDTLS to create
a fresh workspace index; the old cache is not moved or deleted automatically.

The bundled **Clear default JDTLS cache** task only removes caches from the
extension's default OS cache location. When `data_directory` is configured,
delete the `jdtls-*` directories beneath that parent manually, then restart the
language server.

## IntelliJ Language Server (opt-in)

As an alternative to JDTLS, the extension can run JetBrains' [IntelliJ language server](https://www.jetbrains.com/help/intellij-vscode/About-instance.html) (`intellij-server`, the engine behind the "Java and Kotlin by IntelliJ IDEA" VS Code extension).

> [!IMPORTANT]
> `intellij-server` is **proprietary** software governed by the JetBrains User Agreement, and requires an **IntelliJ IDEA Ultimate or All Products Pack subscription** (a 30-day trial is shared with IntelliJ IDEA). The extension downloads it directly from JetBrains (about 390 MB, about 1.6 GB unpacked); it is not redistributed. Zed is not an officially supported client.

On Zed versions that support `opt_in_languages`, list `intellij` under Java’s `language_servers` to enable it. Older versions may request startup by default. If you see an unexpected acceptance prompt, add `"!intellij"` to Java’s `language_servers` to disable it.

The extension requires `accept_eula` before downloading or starting the server. Read the agreement in the server’s `EULA.txt` or the bundled `LICENSE.txt` on [Open VSX](https://open-vsx.org/extension/JetBrains/intellij-server). To accept it and switch Java to IntelliJ, use these settings.

```jsonc
"languages": {
  "Java": {
    // Use IntelliJ instead of JDTLS. Keep "..." so other servers still run.
    "language_servers": ["intellij", "!jdtls", "..."]
  }
},
"lsp": {
  "intellij": {
    "settings": {
      // Required. `true` accepts the JetBrains User Agreement shipped with the
      // server build in use, including builds installed by later updates.
      "accept_eula": true,

      // Optional. Defaults shown in comments.
      "data_sharing": "none",       // "none" | "anonymous" | "full"
      "region": "europe",           // africa | americas | apac | china | europe | middle_east | oceania
      "jvm_args": ["-Xmx4g"],       // appended to IJ_JAVA_OPTIONS
      "license_file": "/path/to/license.key",        // INTELLIJ_SERVER_LICENSE_FILE
      "license_server": "https://license.example",   // JETBRAINS_LICENSE_SERVER (floating licenses)
      // Absolute parent directory for per-project server system directories
      // (<system_path>/intellij-<worktree-hash>; logs are in its system/log).
      // Indexes are kept separately under ~/Library/Caches/JetBrains/IntelliJServer (macOS).
      "system_path": "/path/to/intellij-system",     // default: <OS cache dir>
      "check_updates": "always",                     // same semantics as for JDTLS
      "intellij_server_path": "/path/to/intellij-server-root", // skip the managed download
      "eula_hash": "…",                              // only needed with intellij_server_path, see below

      // Server settings use the VS Code extension's keys, either dotted or
      // nested (both forms are equivalent). Unset keys use VS Code's defaults.
      // Applied at server start (restart the server after changing them):
      "intellij.buildTool": "gradle",                 // when both Maven and Gradle files exist
      "intellij.jdkForSymbolResolution": "/path/to/jdk",
      "intellij.projects": [],                        // externally configured projects
      "intellij.completion": { "caseSensitivity": "firstLetter" },
      // Read live:
      "jetbrains.java.hints.types.local variable": false
    }
  }
}
```

**Licensing.** The VS Code extension activates licenses through its own UI, which Zed cannot show. Instead, provide a license key file through `license_file`, a floating license server through `license_server`, or activate it once from a terminal with the server's `license` command. The launcher is at `<server root>/bin/intellij-server`. The managed download lives in the extension work directory, for example `~/Library/Application Support/Zed/extensions/work/java/intellij/<version>/server` on macOS.

**`intellij_server_path`** must point at the server root, the directory containing `bin/intellij-server` and `EULA.txt`. Zed extensions cannot read files outside their work directory, so with a custom path also set `eula_hash` to the first 16 hex digits of the SHA-256 of that `EULA.txt` (for example `shasum -a 256 EULA.txt | cut -c1-16`). `accept_eula: true` is still required.

**Library sources.** Go-to-definition into the JDK or a dependency opens its source: the extension's proxy extracts the file from the source archive (`src.zip`, `*-sources.jar`) into a read-only, per-user cache in the system temp directory (`intellij_library_sources-<uid>/`, or `intellij_library_sources/` on Windows), which the OS cleans up. Links in hover documentation open the target in Zed; JDK Javadoc pages not shipped in `src.zip` open in the online JDK documentation. Libraries without sources are not decompiled yet.

**Debugging.** The IntelliJ server has its own debugger, exposed as three debug adapters named after its debug types (they need the `intellij` server running for the worktree): `intellij_jvm` (plain JVM launch, and attach), `intellij_gradle` (launch through Gradle) and `intellij_bazel` (launch through Bazel). In `.zed/debug.json`:

```jsonc
[
  {
    "label": "Debug App (IntelliJ)",
    "adapter": "intellij_jvm",
    "request": "launch",
    "mainClass": "example.App",     // required
    "args": ["--verbose"],
    "vmArgs": ["-Xmx1g"],
    "cwd": "$ZED_WORKTREE_ROOT"    // relative paths resolve against the worktree
  },
  {
    "label": "Debug App via Gradle (IntelliJ)",
    "adapter": "intellij_gradle",
    "request": "launch",
    "mainClass": "example.App",
    "gradleArgs": ["--offline"]
  },
  {
    "label": "Attach (IntelliJ)",
    "adapter": "intellij_jvm",
    "request": "attach",
    "hostName": "localhost",
    "port": 5005                   // JDWP port, required
  }
]
```

To make the main-method and test gutter **debug** buttons use the IntelliJ debugger, select it for Java:

```jsonc
"languages": {
  "Java": {
    "language_servers": ["intellij", "!jdtls", "..."],
    "debuggers": ["intellij_jvm"]
  }
}
```

Test buttons are resolved through the server when the session starts: it finds the test at that line, compiles test sources, and launches IntelliJ's test runner (JUnit/TestNG) with the project's test class path. Test output appears in the debug console.

**Current limitations.** Run (non-debug) gutter actions and tasks are build-tool based and work with either server.

## Gradle Build Files

For **Groovy** build scripts (`.gradle`) the extension runs Microsoft's [Gradle Language Server](https://github.com/microsoft/vscode-gradle), giving you completions for Gradle DSL closures, plugin-contributed blocks (e.g. `java {}`, `application {}`), Maven Central dependency coordinates, and syntax diagnostics.

To resolve the *plugin-aware* parts of the model (which plugins are applied, the closures/methods they contribute, and the script classpath), the language server needs the resolved build model. The extension obtains this exactly the way vscode-gradle 3.18 does: a small native binary, `gradle-lsp-bridge`, drives the bundled `gradle-server` over JSON-RPC using a named pipe on Windows or a Unix-domain socket on Unix. Build-model messages are protobuf-encoded and carried as base64 payloads inside the JSON-RPC messages. The bridge keeps a single `gradle-server` process (and its Gradle daemon) warm for the lifetime of the session, so re-syncs after a build-file save are fast. Both the language server and the bridge are downloaded and managed automatically — no configuration is required.

### Kotlin DSL (`.gradle.kts`)

The Gradle Language Server itself is Groovy-only, so it does **not** provide completions or semantic tokens for Kotlin-DSL build scripts. For `.gradle.kts` files the extension instead provides:

- **Syntax highlighting** via the bundled Kotlin grammar.
- **Build-evaluation diagnostics** — when `gradle-server` configures the project, Gradle's own Kotlin-DSL compiler reports errors (unresolved references, invalid dependency notations, etc.). The bridge surfaces these as squiggles on the build file with the correct line.

(The Groovy language server's own — invalid — diagnostics for these files are suppressed, since it cannot parse Kotlin.)

Configuration, when you need it, goes under the `gradle-language-server` language server in your `settings.json` (note: this is a **different** block from `jdtls`):

```jsonc
"lsp": {
  "gradle-language-server": {
    "settings": {
      // All optional — sensible defaults are used when omitted.

      // JDK used to run gradle-server and the Gradle daemon. Falls back to the
      // $JAVA_HOME environment variable. Modern Gradle requires JVM 17+, so set
      // this if your default Java is older. Also accepts the legacy key
      // "java.home". (Same key the jdtls server uses.)
      "java_home": "/path/to/your/JDK17+",

      // Gradle distribution (mirrors the Gradle Language Server's own schema).
      // By default the project's Gradle wrapper is used.
      "gradleWrapperEnabled": true,
      "gradleVersion": null,        // pin a version when the wrapper is disabled
      "gradleHome": null,           // a local Gradle installation directory
      "gradleUserHome": null,       // overrides GRADLE_USER_HOME
      "gradle_jvm_arguments": null, // e.g. "-Xmx2G" for the Gradle build

      // Uses the same always/once/never policy as JDTLS. In "always" mode,
      // successful version checks are cached for 24 hours.
      "check_updates": "always",

      // Path to a locally built gradle-lsp-bridge binary, overriding the
      // managed download. Primarily for development (see Developing Locally).
      "gradle_bridge_path": "/path/to/your/gradle-lsp-bridge"
    }
  }
}
```

> **Note:** The bridge launches `gradle-server` with the JDK resolved from this server's own settings — the `java_home` value under `gradle-language-server` (falling back to the `$JAVA_HOME` environment variable, then an auto-downloaded JDK). Modern Gradle requires JVM 17+, so ensure that JDK satisfies your Gradle distribution.
>
> `java_home` is configured **per language server**: the value under `jdtls` does not carry over to `gradle-language-server` (and vice-versa). This is intentional — JDTLS needs a JDK 25+ to run, while the Gradle daemon only needs 17+ — but it means setting `java_home` under `jdtls` alone won't affect Gradle. Set it under `gradle-language-server` too, or rely on the shared `$JAVA_HOME` fallback that applies to both.

## Project Symbol Search

The extension supports project-wide symbol search with syntax-highlighted results. This feature is powered by JDTLS and can be accessed via Zed's symbol search.

JDTLS uses **CamelCase fuzzy matching** for symbol queries. For example, searching for `EmpMe` would match `EmptyMedia`. The pattern works like `Emp*Me*`, matching the capital letters of CamelCase names.

## Debugger

### Main-method gutter actions

Java main-method gutter positions come from the Tree-sitter runnable queries.
The debug locator recognizes main tasks by their `ZED_JAVA_RUNNABLE=main`
environment marker, independently of the language server and debug adapter.
It then generates a launch configuration for the selected debug adapter.
Neither step calls a language server, starts a debug session, or runs the task's
shell command.

The locator supports the `Java` (JDTLS) and `Metals` debug adapters. With either
adapter selected, Java main-method gutter actions include `Debug: Run <class>`;
no `.zed/debug.json` is required. Other adapters need their own configuration
mapping.

If you disable the built-in Java tasks and provide your own main-method task,
add `"ZED_JAVA_RUNNABLE": "main"` to that task's `env` object to opt in. Its
environment variables are forwarded to the debug configuration, excluding the
locator's `ZED_JAVA_RUNNABLE` and `ZED_JAVA_MAIN_CLASS` metadata.

### Main methods with JDTLS

Use the `Java` debug adapter with JDTLS enabled:

```jsonc
{
  "languages": {
    "Java": {
      "language_servers": ["jdtls", "!metals"],
      "debuggers": ["Java"]
    }
  }
}
```

The gutter scenario records `mainFile: "$ZED_FILE"`, where `$ZED_FILE` is the
Java source file associated with the action, and a `mainClass` hint from the
clicked class. The built-in task supplies this hint through
`"ZED_JAVA_MAIN_CLASS": "$ZED_CUSTOM_java_class_name"`; custom tasks can opt in
with the same metadata. When you start debugging, the adapter asks JDTLS to
resolve the main methods in that file and selects the matching class. It
preserves the resolved fully qualified name and project identity, and builds
before resolving the classpath and starting the session. A failed or cancelled
build stops the launch. JDTLS must have imported the project for this launch step.
Build requests have a five-minute proxy timeout; other requests retain their
five-second timeout.

This selects the clicked class even when a source file contains multiple main
classes, without requiring `.zed/debug.json`. A custom task without a class hint
uses file discovery alone. If multiple entries still match, create a configuration
in `.zed/debug.json` with `mainFile`, `mainClass`, and, if needed, `projectName`
to select the entry. With `mainFile`, `mainClass` accepts either a simple or fully
qualified class name.
Existing launch configurations without `mainFile` retain their current behavior.

### Main methods with Metals

If you use Metals instead of JDTLS, install the
[Scala extension](https://github.com/scalameta/metals-zed) and select its debug
adapter for Java:

```jsonc
{
  "languages": {
    "Java": {
      "language_servers": ["metals", "!jdtls"],
      "debuggers": ["Metals"]
    }
  }
}
```

With the Metals adapter selected, the gutter actions for Java main methods and
their classes include `Debug: Run <class>`. No `.zed/debug.json` is required.
The generated configuration contains `path: "$ZED_FILE"` and
`runType: "runOrTestFile"`. When you start debugging, the Metals adapter contacts
its language server to discover the main class and build target and prepare the
session through its existing build-server integration. Metals must have imported
your project for this launch step. Debugging uses Metals' file discovery rather
than the task's command or arguments.

This requires Metals to be available for Java in your Scala extension
installation, and its DAP proxy to be enabled. The Scala extension's
[debugging documentation](https://github.com/scalameta/metals-zed#debugging)
describes its setup and restrictions.

### Test gutter actions

Test method and class tasks use the `ZED_JAVA_RUNNABLE=test-method` and
`ZED_JAVA_RUNNABLE=test-class` markers. Their existing Run commands are preserved.
The locator creates a `testTarget` containing the source file, class, optional
outer class, and optional method. Discovery and compilation happen only when
you select Debug; creating the gutter action does not contact a language server.
Project-wide test tasks are not converted to debug scenarios.

With JDTLS, the first test debug launch downloads the pinned Microsoft Java Test
Runner. The extension loads the bundles into the running language server, discovers
tests in the selected file, and resolves the framework's launch arguments. JUnit
methods use their JDT handles, including parameter types.
For a custom JDTLS launcher, set `lsp.jdtls.settings.jdtls_home` to the absolute
path of the JDTLS installation that contains `plugins/`. This lets the extension
skip runner bundles already shipped with that installation.
TestNG uses its bundled runner. A local callback socket receives the test runner's
result protocol; this does not provide a test-results explorer. Build failures,
missing targets, and ambiguous method names stop the launch.

Test gutter debugging is available with the `Java` adapter. All invocations of a
parameterized method are selected together.

Custom project tasks that replace the built-in Java tasks must also include the
appropriate marker. Select `Java` in `languages.Java.debuggers` for test debugging.

### Debugging with JDTLS

Debug support is enabled via our [Fork of Java Debug](https://github.com/zed-industries/java-debug), which the extension will automatically download and start for you. Please refer to the [Zed Documentation](https://zed.dev/docs/debugger#getting-started) for general information about how debugging works in Zed.

### Launch Mode

To get started with Java, click the `edit debug.json` button in the Debug menu, and replace the contents of the file with the following:

```jsonc
[
  {
    "adapter": "Java",
    "request": "launch",
    "label": "Launch Debugger",
    // if your project has multiple entry points, specify the one to use:
    // "mainClass": "com.myorganization.myproject.MyMainClass",
    //
    // this effectively sets a breakpoint at your program entry:
    "stopOnEntry": true,
    // the working directory for the debug process
    "cwd": "$ZED_WORKTREE_ROOT"
  }
]
```

You should then be able to start a new Debug Session with the "Launch Debugger" scenario from the debug menu.

### Attach Mode

You can attach to a running JVM process that was started with debug options (e.g. `-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=5005`):

```jsonc
[
  {
    "label": "Attach to JVM (port 5005)",
    "adapter": "Java",
    "request": "attach",
    "hostName": "localhost",
    "port": 5005
  }
]
```

### Debug Configuration Reference

The following options are available in `debug.json` for **launch** configurations:

| Option | Type | Description |
|--------|------|-------------|
| `request` | `"launch"` | Required. The request type. |
| `mainClass` | `string` | Fully qualified class name. Auto-resolved if omitted. |
| `projectName` | `string` | Project name to disambiguate when multiple projects exist. |
| `args` | `string \| string[]` | Command line arguments passed to the program. |
| `vmArgs` | `string \| string[]` | Extra JVM options (e.g. `-Xmx2G -Dprop=value`). |
| `classPaths` | `string[]` | Classpaths for the JVM. Special values: `$Auto`, `$Runtime`, `$Test`. |
| `modulePaths` | `string[]` | Module paths for the JVM. Auto-resolved if omitted. |
| `cwd` | `string` | Working directory. Defaults to the worktree root. |
| `env` | `object` | Extra environment variables for the program. |
| `encoding` | `string` | The `file.encoding` setting for the JVM. |
| `stopOnEntry` | `boolean` | Pause the program after launching. |
| `noDebug` | `boolean` | Launch without attaching the debugger (e.g. for profiling). |
| `console` | `string` | Console type: `internalConsole`, `integratedTerminal`, or `externalTerminal`. |
| `shortenCommandLine` | `string` | Shorten long command lines: `none`, `jarmanifest`, or `argfile`. |
| `launcherScript` | `string` | Path to a custom JVM launcher script. |
| `javaExec` | `string` | Path to a specific Java executable. |

For **attach** configurations:

| Option | Type | Description |
|--------|------|-------------|
| `request` | `"attach"` | Required. The request type. |
| `hostName` | `string` | Host name or IP of the remote debuggee. |
| `port` | `integer` | Debug port of the remote debuggee. |
| `timeout` | `integer` | Timeout before reconnecting in milliseconds (default: 30000). |
| `projectName` | `string` | Project name for source resolution. |

### Single-File Debugging

If you're working a lot with single file debugging, you can use the following `debug.json` config instead:

```jsonc
[
  {
    "label": "Debug $ZED_STEM",
    "adapter": "Java",
    "request": "launch",
    "mainClass": "$ZED_STEM",
    "build": {
      "command": "javac -d . $ZED_FILE",
      "shell": {
        "with_arguments": {
          "program": "/bin/sh",
          "args": ["-c"]
        }
      }
    }
  }
]
```

This will compile and launch the debugger using the currently selected file as the entry point.
Ideally, we would implement a run/debug option directly in the runnables (similar to how the Rust extension does it), which would allow you to easily start a debugging session without explicitly updating the entry point.
Note that integrating the debugger with runnables is currently limited to core languages in Zed, so this is the best workaround for now.

## Launch Scripts (aka Tasks) in Windows

This extension provides tasks for running your application and tests from within Zed via little play buttons next to tests/entry points. However, due to current limitiations of Zed's extension interface, we can not provide scripts that will work across Maven and Gradle on both Windows and Unix-compatible systems, so out of the box the launch scripts only work on Mac and Linux.

There is a fairly straightforward fix that you can apply to make it work on Windows by supplying your own task scripts. Please see [this Issue](https://github.com/zed-extensions/java/issues/94) for information on how to do that and read the [Tasks section in Zeds documentation](https://zed.dev/docs/tasks) for more information.

## Configuring Project Runtimes

If your project targets a Java version different from the one running JDTLS, you can register multiple JDK installations via `java.configuration.runtimes`. JDTLS will use these to compile and run your project at the correct language level, while still running itself on JDK 25+.

```jsonc
"lsp": {
  "jdtls": {
    "settings": {
      // JDK 25+ for running JDTLS itself
      "java_home": "/usr/lib/jvm/java-25-openjdk"
    },
    "initialization_options": {
      "settings": {
        "java": {
          "configuration": {
            "runtimes": [
              {
                "name": "JavaSE-1.8",
                "path": "/usr/lib/jvm/java-8-openjdk"
              },
              {
                "name": "JavaSE-11",
                "path": "/usr/lib/jvm/java-11-openjdk"
              },
              {
                "name": "JavaSE-17",
                "path": "/usr/lib/jvm/java-17-openjdk"
              },
              {
                "name": "JavaSE-21",
                "path": "/usr/lib/jvm/java-21-openjdk",
                "default": true
              }
            ]
          }
        }
      }
    }
  }
}
```

- `name` must match an [execution environment identifier](https://wiki.eclipse.org/Execution_Environments) (e.g. `JavaSE-1.8`, `JavaSE-11`, `JavaSE-17`, `JavaSE-21`). Note that Java 8 uses the `1.8` naming convention while Java 9+ uses the major version number directly.
- `path` is the absolute path to the JDK installation root (the directory containing `bin/java`).
- `default` (optional) — set to `true` on the runtime JDTLS should use when no project-specific source level is detected.

JDTLS will automatically pick the appropriate runtime based on your project's source level (from `pom.xml`, `build.gradle`, or `.classpath`). For example, a Maven project with `<maven.compiler.source>11</maven.compiler.source>` will use the `JavaSE-11` runtime for compilation and code analysis.

> **macOS paths** typically look like `/Library/Java/JavaVirtualMachines/jdk-17.jdk/Contents/Home`
>
> **Windows paths** typically look like `C:\Program Files\Java\jdk-17`

> **Important:** If your default runtime is below Java 17 and you're working with Gradle projects, the Gradle daemon will fail to start because modern Gradle requires JVM 17+. In this case, set `java.import.gradle.java.home` to a JDK 17+ path so that the Gradle daemon uses a compatible JVM independently of your project's compilation runtime. See the [Advanced Configuration](#advanced-configurationjdtls-initialization-options) section below for details.

## Maven Configuration

If your project uses custom or internal Maven repositories, you should point JDTLS at your Maven `settings.xml` so it can resolve dependencies:

```jsonc
"initialization_options": {
  "settings": {
    "java": {
      "configuration": {
        "maven": {
          "userSettings": "~/.m2/settings.xml",
          // Optional: global settings for system-wide configuration
          "globalSettings": "/path/to/global/settings.xml"
        }
      }
    }
  }
}
```

Without this, JDTLS's embedded Maven will only resolve artifacts from Maven Central, which will cause unresolved dependency errors for projects using internal or private repositories.

## External Formatters

If you prefer to use an external formatting tool like `google-java-format` or `palantir-java-format` instead of the built-in Eclipse formatter, you can configure Zed to run these tools on save or format commands.

### Configuring google-java-format

To use `google-java-format` as your external formatter:

1. **Installation**: Download the pre-built native binary for your platform from the [GitHub releases page](https://github.com/google/google-java-format/releases). Place it in a directory that is in your system's `PATH` (e.g., `/usr/local/bin` or `~/.local/bin`), rename it to `google-java-format` (or `google-java-format.exe` on Windows), and ensure it is marked as executable.
   - Alternatively, on macOS, you can install it via Homebrew: `brew install google-java-format`
2. Add the configuration to your Zed `settings.json`:

```json
"languages": {
  "Java": {
    "formatter": {
      "external": {
        "command": "google-java-format",
        "arguments": ["-"]
      }
    }
  }
}
```

If you prefer to format using the AOSP style (4-space indentation), you can pass the `--aosp` flag:

```json
"languages": {
  "Java": {
    "formatter": {
      "external": {
        "command": "google-java-format",
        "arguments": ["--aosp", "-"]
      }
    }
  }
}
```

If you installed it to a custom location not on your `PATH`, specify the absolute path for the `command`:

```json
"languages": {
  "Java": {
    "formatter": {
      "external": {
        "command": "/path/to/google-java-format",
        "arguments": ["-"]
      }
    }
  }
}
```

### Configuring palantir-java-format

To use `palantir-java-format` as your external formatter:

1. **Installation**:
   - **macOS / Linux**: Download the native binary for your architecture from the [Maven Central repository page](https://repo1.maven.org/maven2/com/palantir/javaformat/palantir-java-format-native/). Rename it to `palantir-java-format`, mark it as executable, and place it in a directory in your system's `PATH`.
   - **Windows**: Palantir does not distribute official pre-built native binaries for Windows. You must compile the native executable yourself from [palantir-java-format repository](https://github.com/palantir/palantir-java-format).
2. Add the configuration to your Zed `settings.json` (note that the `--palantir` option is required):

```json
"languages": {
  "Java": {
    "formatter": {
      "external": {
        "command": "palantir-java-format",
        "arguments": ["--palantir", "-"]
      }
    }
  }
}
```

### Running Formatters via JAR File (Alternative)

If a native executable is not available for your platform (or you prefer not to compile/install one), you can run the formatters using their `.jar` files (e.g. the all-deps/shadow JARs) by configuring Zed to launch `java` directly:

#### Using google-java-format JAR

```json
"languages": {
  "Java": {
    "formatter": {
      "external": {
        "command": "java",
        "arguments": ["-jar", "/path/to/google-java-format-all-deps.jar", "-"]
      }
    }
  }
}
```

#### Using palantir-java-format JAR

```json
"languages": {
  "Java": {
    "formatter": {
      "external": {
        "command": "java",
        "arguments": [
          "-jar",
          "/path/to/palantir-java-format-all-deps.jar",
          "--palantir",
          "-"
        ]
      }
    }
  }
}
```

## Advanced Configuration/JDTLS initialization Options

JDTLS provides many configuration options that can be passed via the `initialize` LSP-request. The extension will pass the JSON-object from `lsp.jdtls.initialization_options` in your settings on to JDTLS. Please refer to the [JDTLS Configuration Wiki Page](https://github.com/eclipse-jdtls/eclipse.jdt.ls/wiki/Running-the-JAVA-LS-server-from-the-command-line#initialize-request) for the available options and values.

The extension automatically injects the following defaults into `initialization_options` (unless you override them):

- `workspaceFolders` — set to the worktree root as a `file://` URI
- `extendedClientCapabilities.classFileContentsSupport` — `true` (enables decompiled source navigation)
- `extendedClientCapabilities.resolveAdditionalTextEditsSupport` — `true`

Below is an opinionated example configuration for JDTLS with most options enabled:

```jsonc
"lsp": {
  "jdtls": {
    "initialization_options": {
      "bundles": [],
      // The extension automatically sets this to the worktree root.
      // Override only if your Java project root differs from the opened folder:
      // "workspaceFolders": ["file:///path/to/your/java/project"],
      "settings": {
        "java": {
          "configuration": {
            "updateBuildConfiguration": "automatic",
            "runtimes": [],
            // Path to your Maven settings.xml (for custom/internal repositories)
            "maven": {
              "userSettings": "~/.m2/settings.xml"
            }
          },
          "saveActions": {
            "organizeImports": true
          },
          "compile": {
            "nullAnalysis": {
              "mode": "automatic"
            }
          },
          "references": {
            "includeAccessors": true,
            "includeDecompiledSources": true
          },
          "jdt": {
            "ls": {
              // Enables Protocol Buffer support for .proto files in the project
              "protobufSupport": {
                "enabled": true
              },
              // Enables Groovy support for mixed Java/Groovy projects
              "groovySupport": {
                "enabled": true
              },
              // Enables Kotlin support so JDTLS can resolve Kotlin classes from Java code
              // in mixed Kotlin/Java projects
              "kotlinSupport": {
                "enabled": true
              },
              // Enables Scala support for mixed Java/Scala projects
              "scalaSupport": {
                "enabled": true
              },
              // Enables AspectJ support for projects using aspect-oriented programming
              "aspectjSupport": {
                "enabled": true
              },
              // Enables Android project support
              "androidSupport": {
                "enabled": true
              },
              // Enables the javac-based compilation engine instead of the ECJ compiler
              "javac": {
                "enabled": true
              }
            }
          },
          "eclipse": {
            "downloadSources": true
          },
          "maven": {
            "downloadSources": true,
            "updateSnapshots": true
          },
          "autobuild": {
            "enabled": true
          },
          "maxConcurrentBuilds": 1,
          "inlayHints": {
            "parameterNames": {
              "enabled": "all"
            }
          },
          "signatureHelp": {
            "enabled": true,
            "description": {
              "enabled": true
            }
          },
          "format": {
            "enabled": true,
            "settings": {
              // The formatter config to use
              "url": "~/.config/jdtls/palantir_java_jdtls.xml"
            },
            "onType": {
              "enabled": true
            }
          },
          "contentProvider": {
            "preferred": null
          },
          "import": {
            "gradle": {
              "enabled": true,
              "wrapper": {
                "enabled": true
              },
              // JVM used by the Gradle daemon (must be JVM 17+ for modern Gradle).
              // Set this if your default runtime is a lower version.
              "java": {
                "home": "/path/to/your/JDK17+"
              },
              "annotationProcessing": {
                "enabled": true
              }
            },
            "maven": {
              "enabled": true
            },
            "exclusions": [
              "**/node_modules/**",
              "**/.metadata/**",
              "**/archetype-resources/**",
              "**/META-INF/maven/**",
              "/**/test/**"
            ]
          },
          "completion": {
            "enabled": true,
            "favoriteStaticMembers": [
              "org.junit.Assert.*",
              "org.junit.Assume.*",
              "org.junit.jupiter.api.Assertions.*",
              "org.junit.jupiter.api.Assumptions.*",
              "org.junit.jupiter.api.DynamicContainer.*",
              "org.junit.jupiter.api.DynamicTest.*",
              "org.mockito.Mockito.*",
              "org.mockito.ArgumentMatchers.*"
            ],
            "importOrder": [
              "java",
              "javax",
              "com",
              "org"
            ],
            "postfix": {
              "enabled": true
            },
            "chain": {
              "enabled": true
            },
            "guessMethodArguments": "insertParameterNames",
            "overwrite": true
          },
          "errors": {
            "incompleteClasspath": {
              "severity": "warning"
            }
          },
          "implementationCodeLens": "all",
          "referencesCodeLens": {
            "enabled": true
          }
        }
      }
    }
  }
}
```

If you're working without a Gradle or Maven project, and the following error `The declared package "Example" does not match the expected package ""` pops up, consider adding these settings under

```text
MyProject/
 ├── .zed/
 │   └── settings.json
```

```jsonc
"lsp": {
  "jdtls": {
    "initialization_options": {
      "settings": {
        "java": {
          "project": {
            "sourcePaths": [".", "src"],
          }
        }
      }
    }
  }
}
```

If changes are not picked up, clean JDTLS' cache (from a java file run the task `Clear JDTLS cache`) and restart the language server.

## Architecture Note

The extension uses three native binaries, each automatically downloaded from the [extension repository releases](https://github.com/zed-extensions/java/releases) and requiring no user configuration. Their managed versions are always bound to the extension version, so they do not use the 24-hour version cache and are not affected by `check_updates`. Explicit path settings and root-level development binaries installed with the `*-install` recipes still override the managed binaries:

- **`jdtls-proxy`** wraps the JDTLS process, enabling the extension to communicate with JDTLS for features like debug class resolution and classpath queries.
- **`intellij-proxy`** wraps the IntelliJ server, opens library sources from JARs and translates debugger source paths for Zed.
- **`gradle-lsp-bridge`** bridges Zed to the Gradle Language Server and drives vscode-gradle 3.18's bundled `gradle-server` over JSON-RPC using a named pipe on Windows or a Unix-domain socket on Unix. Protobuf-encoded build-model messages are carried as base64 payloads inside JSON-RPC (see [Gradle Build Files](#gradle-build-files)). It is kept as a separate binary from the deliberately lean JDTLS proxy.

## Developing Locally

If you want to contribute to this extension or test local changes, you can install it as a dev extension. Refer to the [Zed documentation on developing extensions](https://zed.dev/docs/extensions/developing-extensions) for full details.

### Prerequisites

- [Rust](https://rustup.rs/) toolchain
- The `wasm32-wasip2` target: `rustup target add wasm32-wasip2`
- [just](https://github.com/casey/just) command runner (optional but recommended)

### Installing as a Dev Extension

1. Clone the repository:

   ```sh
   git clone https://github.com/zed-extensions/java.git
   cd java
   ```

2. Make sure you are on the branch that contains the feature or fix you want to test:

   ```sh
   git branch --show-current
   # Switch if needed:
   git checkout <feature-branch>
   ```

3. In Zed, open the extensions panel (`zed: extensions` in the command palette), click the **Install Dev Extension** button, and select the cloned repository folder.

   Zed will build the WASM extension automatically and load it. After making changes to the extension source, use **Rebuild Dev Extension** from the command palette to pick them up.

### Using the `justfile`

The project includes a `justfile` with common development tasks:

| Recipe | Description |
|--------|-------------|
| `just proxy-build` | Build the JDTLS and IntelliJ proxies in debug mode |
| `just proxy-release` | Build both Java proxies in release mode |
| `just proxy-install` | Build both Java proxies and copy them to the extension workdir |
| `just bridge-build` | Build the gradle-lsp-bridge binary in debug mode |
| `just bridge-release` | Build the gradle-lsp-bridge binary in release mode |
| `just bridge-install` | Build release gradle-lsp-bridge and copy it to the extension workdir |
| `just ext-build` | Build the WASM extension in release mode |
| `just fmt` | Format all code (Rust + tree-sitter queries) |
| `just clippy` | Run clippy on all crates |
| `just lint` | Format and lint all code |
| `just all` | Lint, build extension, and install all native binaries |

### Testing Local Binary Changes

The native binaries (`jdtls-proxy`, `intellij-proxy`, and `gradle-lsp-bridge`) are **not** rebuilt when you use "Rebuild Dev Extension" — and by default the extension downloads release binaries from GitHub. There are two ways to run a local build instead.

#### Option A: Install into the extension workdir (recommended)

The `*-install` recipes build the release binary and copy it into the extension's working directory, where the extension picks it up in place of the downloaded release:

```sh
just proxy-install     # jdtls-proxy and intellij-proxy
just bridge-install    # gradle-lsp-bridge
```

Each copies to the `bin/` directory of the Zed extension workdir:

- **macOS**: `~/Library/Application Support/Zed/extensions/work/java/bin/`
- **Linux**: `~/.local/share/zed/extensions/work/java/bin/`
- **Windows**: `%LOCALAPPDATA%/Zed/extensions/work/java/bin/`

After installing, restart the language server in Zed (`jdtls`, `intellij`, or `gradle-language-server`) for the change to take effect.

#### Option B: Point a path setting at your `target/` build

Build the binary without installing it, then point the extension directly at it with the corresponding path setting:

```sh
just proxy-release     # or: just bridge-release
```

```jsonc
"lsp": {
  "jdtls": {
    "settings": {
      // Absolute path to your locally built proxy. Replace <target> with your
      // host triple, e.g. aarch64-apple-darwin (run `rustc -vV | grep host`).
      "lsp_proxy_path": "/path/to/java/target/<target>/release/jdtls-proxy"
    }
  },
  "intellij": {
    "settings": { "lsp_proxy_path": "/path/to/java/target/<target>/release/intellij-proxy" }
  },
  "gradle-language-server": {
    "settings": {
      "gradle_bridge_path": "/path/to/java/target/<target>/release/gradle-lsp-bridge"
    }
  }
}
```

When a path setting is provided, the extension uses that binary as-is and skips the managed download entirely — so there's no need to set `check_updates`. Rebuild and restart the language server to pick up changes.

> **Note:** The bridge's protobuf message definitions mirror vscode-gradle 3.18's bundled `gradle.proto` contract. The schema is retained in `gradle-bridge/proto/gradle.proto`, with the corresponding Rust message types under `gradle-bridge/src/gen/`.

### Remote Development (SSH)

When using [Zed's remote development](https://zed.dev/docs/remote-development) over SSH, the language server and all native binaries run on the **remote host**, not your local machine. For standard use they are auto-downloaded from GitHub releases for the remote server's platform — no action is needed.

However, if you're **testing local binary changes** against a remote host, you need to get the binary onto the remote server yourself. The path settings (`lsp_proxy_path`, `gradle_bridge_path`) are resolved on the remote host, so once the binary is there you point the setting at it exactly as you would locally.

On remote hosts, extensions are stored under a **different path** than on your local machine — typically:

```text
~/.local/share/zed/remote_extensions/work/java/bin/
```

> **Tip:** If you're unsure of the exact path, SSH into the remote and look for it:
>
> ```sh
> find ~/.local/share/zed -type d -name "bin" 2>/dev/null
> ```

#### Option A: Build on the remote directly

If you have Rust installed on the remote server, clone the repo there and build natively:

```sh
# On the remote host
git clone https://github.com/zed-extensions/java.git
cd java
cargo build --release -p jdtls-proxy -p intellij-proxy -p gradle-lsp-bridge
# Binaries are at: <repo>/target/release/{jdtls-proxy,intellij-proxy,gradle-lsp-bridge}

# Copy to the remote extensions workdir
mkdir -p ~/.local/share/zed/remote_extensions/work/java/bin
cp target/release/jdtls-proxy \
   target/release/intellij-proxy \
   target/release/gradle-lsp-bridge \
   ~/.local/share/zed/remote_extensions/work/java/bin/
```

#### Option B: Cross-compile locally and copy

If you prefer to build on your local machine, cross-compile for the remote target (typically Linux x86_64 or aarch64) and `scp` the binaries anywhere on the remote:

```sh
# Build for the remote's target
cargo build --release --target x86_64-unknown-linux-gnu -p jdtls-proxy -p intellij-proxy -p gradle-lsp-bridge
# You may need: rustup target add x86_64-unknown-linux-gnu (and a linker in .cargo/config.toml)

# Copy the binaries to the remote server
scp target/x86_64-unknown-linux-gnu/release/jdtls-proxy \
    target/x86_64-unknown-linux-gnu/release/intellij-proxy \
    target/x86_64-unknown-linux-gnu/release/gradle-lsp-bridge \
    user@remote:~/java-bins/
```

Then set the path settings to the remote paths and restart the language server:

```jsonc
"lsp": {
  "jdtls": {
    "settings": { "lsp_proxy_path": "/home/user/java-bins/jdtls-proxy" }
  },
  "intellij": {
    "settings": { "lsp_proxy_path": "/home/user/java-bins/intellij-proxy" }
  },
  "gradle-language-server": {
    "settings": { "gradle_bridge_path": "/home/user/java-bins/gradle-lsp-bridge" }
  }
}
```
