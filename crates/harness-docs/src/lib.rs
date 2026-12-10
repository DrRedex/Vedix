//! Master Engineering Packet (Typst + Markdown bundle) compiler stub (scheduled for WP5).

/// Placeholder packet export options.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PacketExportOptions {
    pub include_source_bundle: bool,
    pub include_verification_logs: bool,
}
