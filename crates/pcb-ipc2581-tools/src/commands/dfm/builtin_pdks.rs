/// A bundled process definition, addressable by its exact `name`.
#[derive(serde::Serialize)]
pub struct BuiltinPdk {
    pub name: &'static str,
    pub profile: Option<&'static str>,
    pub source: &'static str,
}

const GLOBAL: &str = include_str!("../../../pdks/global.toml");
const IPC: &str = include_str!("../../../pdks/ipc.toml");

pub(super) const BUILTIN_PDKS: &[BuiltinPdk] = &[
    BuiltinPdk {
        name: "standard",
        profile: None,
        source: include_str!("../../../pdks/standard.toml"),
    },
    BuiltinPdk {
        name: "global",
        profile: None,
        source: GLOBAL,
    },
];

// Keep old commands working without advertising legacy selectors as fabrication options.
pub(super) fn find(name: &str) -> Option<&'static BuiltinPdk> {
    match name {
        "jlc" => find("global"),
        "jlcpcb-1oz" => Some(&BuiltinPdk {
            name: "global",
            profile: Some("one-ounce"),
            source: GLOBAL,
        }),
        "advanced" => Some(&BuiltinPdk {
            name: "advanced",
            profile: None,
            source: include_str!("../../../pdks/advanced.toml"),
        }),
        "ipc" => Some(&BuiltinPdk {
            name: "ipc",
            profile: Some("2b"),
            source: IPC,
        }),
        _ => BUILTIN_PDKS
            .iter()
            .chain(LEGACY_IPC)
            .find(|pdk| pdk.name == name),
    }
}

macro_rules! ipc_profiles {
    ($($profile:literal),*) => {
        &[$(BuiltinPdk { name: concat!("ipc-", $profile), profile: Some($profile), source: IPC }),*]
    };
}

const LEGACY_IPC: &[BuiltinPdk] =
    ipc_profiles!("1a", "1b", "1c", "2a", "2b", "2c", "3a", "3b", "3c");
