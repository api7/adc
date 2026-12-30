//! What the published packages do not tell. The texts are in `texts/`.

/// A crate published without a license text. The entry only holds for the version it was
/// checked against: after an update, look for the text in the new version and upstream again.
pub struct MissingText {
    pub krate: &'static str,
    pub version: &'static str,
    pub license: &'static str,
    pub source: &'static str,
    pub text: &'static str,
}

/// Code of another project inside a crate, which the license files of that crate do not
/// credit. `evidence` is a file of the crate and a string in it that shows the origin. When
/// it is gone, check whether the code is still there.
pub struct Embedded {
    pub name: &'static str,
    pub license: &'static str,
    pub inside: &'static str,
    pub evidence: (&'static str, &'static str),
    pub copyright: Option<&'static str>,
    pub source: &'static str,
    pub text: &'static str,
}

/// The `NOTICE` file of the upstream repository, for a crate published without it. Bound to
/// the version like `MissingText`.
pub struct MissingNotice {
    pub krate: &'static str,
    pub version: &'static str,
    pub source: &'static str,
    pub text: &'static str,
}

/// The Unicode license, with the copyright years of one Unicode version.
macro_rules! unicode_license {
    ($year:literal) => {
        concat!(
            "UNICODE LICENSE V3\n\nCOPYRIGHT AND PERMISSION NOTICE\n\nCopyright © 1991-",
            $year,
            " Unicode, Inc.\n\n",
            include_str!("../texts/unicode-terms.txt")
        )
    };
}

/// Unicode data with the `evidence` of its version.
macro_rules! unicode_data {
    ($inside:literal, $file:literal, $evidence:literal, $year:literal) => {
        Embedded {
            name: "Unicode Character Database",
            license: "Unicode-3.0",
            inside: $inside,
            evidence: ($file, $evidence),
            copyright: None,
            source: "https://www.unicode.org/license.txt",
            text: unicode_license!($year),
        }
    };
}

pub const APACHE_2_0: &str = include_str!("../texts/apache-2.0.txt");
pub const MUSL: &str = include_str!("../texts/musl.txt");
/// The musl release `texts/musl.txt` comes from, as `libc.a` of the Rust toolchain reports it.
pub const MUSL_VERSION: &str = "1.2.5";

/// LLVM libunwind, which the musl targets link from `libunwind.a` of the Rust toolchain.
pub const LIBUNWIND: &str = include_str!("../texts/libunwind.txt");

const KUBE: (&str, &str) = (
    "https://github.com/kube-rs/kube/blob/main/LICENSE",
    include_str!("../texts/kube.txt"),
);
const OPENTELEMETRY: (&str, &str) = (
    "https://github.com/open-telemetry/opentelemetry-rust/blob/main/LICENSE",
    APACHE_2_0,
);
const JSONSCHEMA: (&str, &str) = (
    "https://github.com/Stranger6667/jsonschema/blob/master/LICENSE",
    include_str!("../texts/jsonschema.txt"),
);
const MIMALLOC: (&str, &str) = (
    "https://github.com/microsoft/mimalloc/blob/main3/LICENSE",
    include_str!("../texts/mimalloc.txt"),
);
const NUGINE_SIMD: (&str, &str) = (
    "https://github.com/Nugine/simd/blob/main/LICENSE",
    include_str!("../texts/nugine-simd.txt"),
);
const ASN1_RS: (&str, &str) = (
    "https://github.com/rusticata/asn1-rs/blob/master/LICENSE-MIT",
    include_str!("../texts/asn1-rs.txt"),
);

const fn missing(
    krate: &'static str,
    version: &'static str,
    license: &'static str,
    (source, text): (&'static str, &'static str),
) -> MissingText {
    MissingText {
        krate,
        version,
        license,
        source,
        text,
    }
}

pub const MISSING_TEXTS: &[MissingText] = &[
    missing("asn1-rs-impl", "0.2.0", "MIT/Apache-2.0", ASN1_RS),
    missing("jsonschema-graph", "0.68.0", "MIT", JSONSCHEMA),
    missing("jsonschema-regex", "0.68.0", "MIT", JSONSCHEMA),
    missing("jsonschema-value", "0.68.0", "MIT", JSONSCHEMA),
    missing("kube", "5.3.0", "Apache-2.0", KUBE),
    missing("kube-client", "5.3.0", "Apache-2.0", KUBE),
    missing("kube-core", "5.3.0", "Apache-2.0", KUBE),
    missing("kube-derive", "5.3.0", "Apache-2.0", KUBE),
    missing("kube-runtime", "5.3.0", "Apache-2.0", KUBE),
    missing("libmimalloc-sys", "3.7.3", "MIT", MIMALLOC),
    missing("mimalloc", "3.7.3", "MIT", MIMALLOC),
    missing("opentelemetry", "0.33.1", "Apache-2.0", OPENTELEMETRY),
    missing("opentelemetry-http", "0.33.1", "Apache-2.0", OPENTELEMETRY),
    missing("opentelemetry-otlp", "0.33.1", "Apache-2.0", OPENTELEMETRY),
    missing("opentelemetry-proto", "0.33.1", "Apache-2.0", OPENTELEMETRY),
    missing(
        "opentelemetry-semantic-conventions",
        "0.33.1",
        "Apache-2.0",
        OPENTELEMETRY,
    ),
    missing("opentelemetry_sdk", "0.33.1", "Apache-2.0", OPENTELEMETRY),
    missing("uuid-simd", "0.8.0", "MIT", NUGINE_SIMD),
    missing("vsimd", "0.8.0", "MIT", NUGINE_SIMD),
];

pub const MISSING_NOTICES: &[MissingNotice] = &[
    MissingNotice {
        krate: "aws-lc-rs",
        version: "1.18.0",
        source: "https://github.com/aws/aws-lc-rs/blob/main/NOTICE",
        text: "AWS Libcrypto for Rust\n\
               Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.\n\n\
               Based on ring\n\
               Copyright Brian Smith",
    },
    MissingNotice {
        krate: "aws-lc-sys",
        version: "0.44.0",
        source: "https://github.com/aws/aws-lc/blob/v5.5.0/NOTICE",
        text: "AWS-LC\n\
               Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.",
    },
];

pub const EMBEDDED: &[Embedded] = &[
    Embedded {
        name: "Abseil SwissTable",
        license: "Apache-2.0",
        inside: "hashbrown",
        evidence: (
            "src/lib.rs",
            "a Rust port of Google's high-performance [SwissTable]",
        ),
        copyright: Some("The Abseil Authors"),
        source: "https://github.com/abseil/abseil-cpp/blob/master/LICENSE",
        text: APACHE_2_0,
    },
    Embedded {
        name: "coloriz",
        license: "MIT",
        inside: "nu-ansi-term",
        evidence: ("src/rgb.rs", "https://github.com/navierr/coloriz"),
        copyright: None,
        source: "LICENSE of https://crates.io/crates/coloriz/0.2.0",
        text: include_str!("../texts/coloriz.txt"),
    },
    Embedded {
        name: "dial9-tokio-telemetry",
        license: "Apache-2.0",
        inside: "tower-http",
        evidence: ("src/macros.rs", "https://github.com/dial9-rs/dial9"),
        copyright: Some("The dial9 authors"),
        source: "https://github.com/dial9-rs/dial9/blob/main/LICENSE",
        text: include_str!("../texts/dial9.txt"),
    },
    Embedded {
        name: "fast_float",
        license: "Apache-2.0 OR MIT OR BSL-1.0",
        inside: "minimal-lexical",
        evidence: ("src/lemire.rs", "https://github.com/fastfloat/fast_float"),
        copyright: None,
        source: "https://github.com/fastfloat/fast_float/blob/main/LICENSE-MIT",
        text: include_str!("../texts/fast_float.txt"),
    },
    Embedded {
        name: "fast-float-rust",
        license: "MIT OR Apache-2.0",
        inside: "minimal-lexical",
        evidence: (
            "src/lemire.rs",
            "https://github.com/aldanor/fast-float-rust",
        ),
        copyright: None,
        source: "https://github.com/aldanor/fast-float-rust/blob/master/LICENSE-APACHE",
        text: include_str!("../texts/fast-float-rust.txt"),
    },
    Embedded {
        name: "fast-hex",
        license: "MIT",
        inside: "const-hex",
        evidence: ("src/arch/x86.rs", "https://github.com/zbjornson/fast-hex"),
        copyright: None,
        source: "https://github.com/zbjornson/fast-hex/blob/master/LICENSE",
        text: include_str!("../texts/fast-hex.txt"),
    },
    Embedded {
        name: "faster-hex",
        license: "MIT",
        inside: "const-hex",
        evidence: (
            "src/arch/x86.rs",
            "https://github.com/nervosnetwork/faster-hex",
        ),
        copyright: None,
        source: "https://github.com/nervosnetwork/faster-hex/blob/master/LICENSE",
        text: include_str!("../texts/faster-hex.txt"),
    },
    Embedded {
        name: "JSON Schema meta-schemas",
        license: "BSD-3-Clause OR AFL-3.0",
        inside: "referencing",
        evidence: (
            "metaschemas/draft2020-12/schema.json",
            "https://json-schema.org/draft/2020-12/schema",
        ),
        copyright: None,
        source: "https://github.com/json-schema-org/json-schema-spec/blob/main/LICENSE",
        text: include_str!("../texts/json-schema-spec.txt"),
    },
    Embedded {
        name: "Kubernetes API definitions",
        license: "Apache-2.0",
        inside: "k8s-openapi",
        evidence: (
            "src/v1_37/api/core/v1/pod.rs",
            "Generated from definition io.k8s.api.core.v1.Pod",
        ),
        copyright: Some("The Kubernetes Authors"),
        source: "https://github.com/kubernetes/kubernetes/blob/master/LICENSE",
        text: APACHE_2_0,
    },
    Embedded {
        name: "OpenTelemetry semantic conventions",
        license: "Apache-2.0",
        inside: "opentelemetry-semantic-conventions",
        evidence: ("src/attribute.rs", "generate-consts-from-spec.sh"),
        copyright: Some("The OpenTelemetry Authors"),
        source: "https://github.com/open-telemetry/semantic-conventions/blob/main/LICENSE",
        text: APACHE_2_0,
    },
    Embedded {
        name: "rust-lexical",
        license: "MIT OR Apache-2.0",
        inside: "serde_json",
        evidence: (
            "src/lexical/algorithm.rs",
            "https://github.com/Alexhuszagh/rust-lexical",
        ),
        copyright: Some("Alex Huszagh"),
        source: "https://github.com/Alexhuszagh/rust-lexical/blob/main/LICENSE-MIT",
        text: include_str!("../texts/rust-lexical.txt"),
    },
    Embedded {
        name: "simdjson",
        license: "Apache-2.0 OR MIT",
        inside: "simdutf8",
        evidence: ("src/lib.rs", "https://github.com/simdjson/simdjson"),
        copyright: None,
        source: "https://github.com/simdjson/simdjson/blob/master/LICENSE-MIT",
        text: include_str!("../texts/simdjson.txt"),
    },
    Embedded {
        name: "textwrap",
        license: "MIT",
        inside: "clap_builder",
        evidence: ("src/output/textwrap/mod.rs", "Fork of `textwrap` crate"),
        copyright: None,
        source: "https://github.com/mgeisler/textwrap/blob/main/LICENSE",
        text: include_str!("../texts/textwrap.txt"),
    },
    // The years are those in the data files of the Unicode version.
    unicode_data!(
        "pest",
        "src/unicode/category.rs",
        "Unicode version: 18.0.0",
        "2026"
    ),
    unicode_data!(
        "regex-automata",
        "src/util/unicode_data/perl_word.rs",
        "Unicode version: 16.0.0",
        "2024"
    ),
    unicode_data!(
        "ucd-trie",
        "src/general_category.rs",
        "Unicode version: 18.0.0",
        "2026"
    ),
    unicode_data!(
        "unicode-general-category",
        "src/lib.rs",
        "UNICODE_VERSION: (u64, u64, u64) = (16, 0, 0)",
        "2024"
    ),
    unicode_data!(
        "unicode-width",
        "src/tables.rs",
        "UNICODE_VERSION: (u8, u8, u8) = (17, 0, 0)",
        "2025"
    ),
    Embedded {
        name: "hyper-tls",
        license: "MIT OR Apache-2.0",
        inside: "hyper-rustls",
        evidence: ("src/stream.rs", "Copied from hyperium/hyper-tls#62e3376"),
        copyright: None,
        source: "https://github.com/hyperium/hyper-tls/blob/master/LICENSE-MIT",
        text: include_str!("../texts/hyper-tls.txt"),
    },
    Embedded {
        name: "zmij (C++)",
        license: "MIT",
        inside: "zmij",
        evidence: ("src/lib.rs", "a line-by-line port of Victor Zverovich's"),
        copyright: None,
        source: "https://github.com/vitaut/zmij/blob/main/LICENSE",
        text: include_str!("../texts/zmij.txt"),
    },
];
