//! Configuration for the PerNet manager.
//!
//! This module contains the configuration for the PeerNet manager.
//! It regroups all the information needed to initialize a PeerNet manager.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::context::Context;
use crate::messages::MessagesHandler;
use crate::peer::InitConnectionHandler;
use crate::peer_id::PeerId;

pub const RATE_LIMIT: u64 = u64::MAX; //1024 * 1024 * 120; // 120 Mo / sec

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
pub struct PeerNetCategoryInfo {
    pub max_in_connections: usize,
    pub max_in_connections_per_ip: usize,
    pub max_out_connections: usize,
}

pub type PeerNetCategories = HashMap<String, (Vec<IpAddr>, PeerNetCategoryInfo)>;

/// Struct containing the configuration for the PeerNet manager.
pub struct PeerNetConfiguration<
    Id: PeerId,
    Ctx: Context<Id>,
    I: InitConnectionHandler<Id, Ctx, M>,
    M: MessagesHandler<Id>,
> {
    /// Context that can save useful data such as our private key or our peer_id
    pub context: Ctx,
    /// Optional function to trigger at handshake
    /// (local keypair, endpoint to the peer, remote peer_id, active_connections)
    pub init_connection_handler: I,
    /// Optional features to enable for the manager
    pub optional_features: PeerNetFeatures,
    /// Structure for message handler
    pub message_handler: M,
    /// Maximum number of in connections if we have more we just don't accept the connection
    pub max_in_connections: usize,
    /// Maximum size of a message that we can read
    pub max_message_size: usize,
    /// Size of send data channel
    pub send_data_channel_size: usize,
    /// Bytes that may wait in the send data channels of one peer, both priorities together:
    /// `try_send` refuses a message past it. A message larger than this by itself is still taken
    /// when nothing waits. `usize::MAX`: only the number of messages is bounded.
    pub send_data_channel_max_bytes: usize,
    /// Number of bytes we can read/write in `rate_time_window`
    pub rate_limit: u64,
    /// Window of time we wait between each read/write
    pub rate_time_window: Duration,
    /// Maximum tokens store in the Limiter. Refer to the stream_limiter crate documentation.
    pub rate_bucket_size: u64,
    /// List of categories of peers
    pub peers_categories: PeerNetCategories,
    /// Default category info for all peers not in a specific category (category info, number of connections accepted only for handshake //TODO: Remove when refactored on massa side)
    pub default_category_info: PeerNetCategoryInfo,
    pub _phantom: std::marker::PhantomData<Id>,
    /// Timeout for write
    pub write_timeout: Duration,
    /// Timeout for read
    pub read_timeout: Duration,
}

impl<
        Id: PeerId,
        Ctx: Context<Id>,
        I: InitConnectionHandler<Id, Ctx, M>,
        M: MessagesHandler<Id>,
    > PeerNetConfiguration<Id, Ctx, I, M>
{
    pub fn default(init_connection_handler: I, message_handler: M, context: Ctx) -> Self {
        PeerNetConfiguration {
            context,
            max_in_connections: 10,
            init_connection_handler,
            optional_features: PeerNetFeatures::default(),
            message_handler,
            peers_categories: HashMap::new(),
            max_message_size: 1048576000,
            send_data_channel_size: 10000,
            send_data_channel_max_bytes: usize::MAX,
            default_category_info: PeerNetCategoryInfo {
                max_in_connections: 0,
                max_in_connections_per_ip: 0,
                max_out_connections: 0,
            },
            rate_time_window: Duration::from_secs(1),
            rate_bucket_size: RATE_LIMIT.saturating_mul(3),
            rate_limit: RATE_LIMIT,
            _phantom: std::marker::PhantomData,
            write_timeout: Duration::from_secs(7),
            read_timeout: Duration::from_secs(7),
        }
    }
}

#[derive(Clone, Default)]
pub struct PeerNetFeatures {}
