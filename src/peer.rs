//! Every information about a peer (not used for now)

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::{fmt::Debug, net::SocketAddr};

use crate::config::PeerNetCategoryInfo;
use crate::context::Context;
use crate::error::{PeerNetError, PeerNetResult};
use crate::messages::{MessagesHandler, MessagesSerializer};
use crate::peer_id::PeerId;
use crossbeam::channel::bounded;
use crossbeam::{
    channel::{Receiver, Sender, TryRecvError},
    select,
};

use crate::{
    network_manager::SharedActiveConnections,
    transports::{endpoint::Endpoint, TransportType},
};

pub trait InitConnectionHandler<Id: PeerId, Ctx: Context<Id>, M: MessagesHandler<Id>>:
    Send + Clone + 'static
{
    fn perform_handshake(
        &mut self,
        context: &Ctx,
        endpoint: &mut Endpoint,
        _listeners: &HashMap<SocketAddr, TransportType>,
        _messages_handler: M,
    ) -> PeerNetResult<Id> {
        endpoint.handshake(context.clone())
    }

    fn fallback_function(
        &mut self,
        _context: &Ctx,
        _endpoint: &mut Endpoint,
        _listeners: &HashMap<SocketAddr, TransportType>,
    ) -> PeerNetResult<()> {
        // TODO ?
        Ok(())
    }
}

/// Outbound send handles for a peer connection.
///
/// `Clone` is cheap (`crossbeam::Sender` clones) and lets callers detach a send
/// handle from `ActiveConnections` so serialization/enqueue does not hold the
/// global connections lock.
#[derive(Clone)]
pub struct SendChannels {
    low_priority: Sender<QueuedData>,
    high_priority: Sender<QueuedData>,
    /// Bytes waiting in the two channels
    queued_bytes: Arc<AtomicUsize>,
    /// Limit of `queued_bytes` for `try_send`
    max_queued_bytes: usize,
}

/// A message in a send channel, counted in the bytes that wait there until it is dropped: once
/// written, or with the channel.
struct QueuedData {
    data: Vec<u8>,
    queued_bytes: Arc<AtomicUsize>,
}

impl QueuedData {
    fn new(data: Vec<u8>, queued_bytes: &Arc<AtomicUsize>) -> Self {
        queued_bytes.fetch_add(data.len(), Ordering::AcqRel);
        Self {
            data,
            queued_bytes: queued_bytes.clone(),
        }
    }
}

impl Drop for QueuedData {
    fn drop(&mut self) {
        self.queued_bytes
            .fetch_sub(self.data.len(), Ordering::AcqRel);
    }
}

impl SendChannels {
    /// The channels of a peer: `(channels, low priority receiver, high priority receiver)`
    fn new(
        channel_size: usize,
        max_queued_bytes: usize,
    ) -> (Self, Receiver<QueuedData>, Receiver<QueuedData>) {
        let (low_priority, low_receiver) = bounded(channel_size);
        let (high_priority, high_receiver) = bounded(channel_size);
        let channels = Self {
            low_priority,
            high_priority,
            queued_bytes: Arc::default(),
            max_queued_bytes,
        };
        (channels, low_receiver, high_receiver)
    }

    /// Bytes of the messages that wait to be written to the peer, both priorities together
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }

    pub fn send<T, MS: MessagesSerializer<T>>(
        &self,
        message_serializer: &MS,
        message: T,
        high_priority: bool,
    ) -> PeerNetResult<()> {
        let mut data = Vec::new();
        message_serializer.serialize(&message, &mut data)?;
        let data = QueuedData::new(data, &self.queued_bytes);
        if high_priority {
            self.high_priority.send(data).map_err(|err| {
                PeerNetError::SendError.new("send sendchannels highprio", err, None)
            })?;
        } else {
            self.low_priority.send(data).map_err(|err| {
                PeerNetError::SendError.new("send sendchannels lowprio", err, None)
            })?;
        }
        Ok(())
    }

    /// Queues `message`, unless the channel is full or `send_data_channel_max_bytes` would be
    /// exceeded.
    pub fn try_send<T, MS: MessagesSerializer<T>>(
        &self,
        message_serializer: &MS,
        message: T,
        high_priority: bool,
    ) -> PeerNetResult<()> {
        let mut data = Vec::new();
        message_serializer.serialize(&message, &mut data)?;
        let size = data.len();
        // counted first, so that concurrent senders do not all see the same room
        let data = QueuedData::new(data, &self.queued_bytes);
        let queued = self.queued_bytes();
        if queued > self.max_queued_bytes && queued > size {
            return Err(PeerNetError::SendError.error(
                "try_send sendchannels",
                Some(format!(
                    "{} bytes wait for this peer, at most {} may",
                    queued - size,
                    self.max_queued_bytes
                )),
            ));
        }
        if high_priority {
            self.high_priority.try_send(data).map_err(|err| {
                PeerNetError::SendError.new("try_send sendchannels highprio", err, None)
            })?;
        } else {
            self.low_priority.try_send(data).map_err(|err| {
                PeerNetError::SendError.new("try_send sendchannels lowprio", err, None)
            })?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerConnectionType {
    IN,
    OUT,
}

pub struct PeerConnection {
    // if handshake passed then the channel with write thread is created
    pub send_channels: SendChannels,
    //TODO: Should be only the field that allow to shutdown the connection. As it's
    //transport specific, it should be a wrapped type `ShutdownHandle`
    pub endpoint: Endpoint,
    // Determine if the connection is an out or in one
    pub connection_type: PeerConnectionType,
    // Category name
    pub category_name: Option<String>,
}

impl PeerConnection {
    pub fn shutdown(&mut self) {
        self.endpoint.shutdown();
    }
}

//TODO: Proper debug
impl Debug for PeerConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConnection")
            .field("send_channels", &"SendChannels")
            .field("endpoint", &"Endpoint")
            .field("category_nae", &format!("{:?}", self.category_name))
            .finish()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn new_peer<
    Id: PeerId,
    Ctx: Context<Id>,
    T: InitConnectionHandler<Id, Ctx, M>,
    M: MessagesHandler<Id>,
>(
    context: Ctx,
    mut endpoint: Endpoint,
    mut handshake_handler: T,
    message_handler: M,
    active_connections: SharedActiveConnections<Id>,
    peer_stop: Receiver<()>,
    connection_type: PeerConnectionType,
    category_name: Option<String>,
    category_info: PeerNetCategoryInfo,
) {
    //TODO: All the unwrap should pass the error to a function that remove the peer from our records
    std::thread::Builder::new()
        .name("peer_thread".into())
        .spawn(move || {
        let listeners = {
            let active_connections = active_connections.read();
            active_connections.listeners.clone()
        };
        //HANDSHAKE
        let peer_id = match handshake_handler.perform_handshake(
            &context,
            &mut endpoint,
            &listeners,
            message_handler.clone(),
        ) {
            Ok(peer_id) => peer_id,
            Err(_) => {
                {
                    let mut write_active_connections = active_connections.write();
                    if connection_type == PeerConnectionType::IN {
                        write_active_connections
                            .in_connection_queue
                            .retain(|addr| addr != endpoint.get_target_addr());
                    } else {
                        write_active_connections
                            .out_connection_queue
                            .retain(|addr| addr != endpoint.get_target_addr());
                    }
                    write_active_connections.compute_counters();
                }
                return;
            }
        };

        let channel_size = endpoint.get_data_channel_size();

        let (send_channels, low_write_rx, high_write_rx) =
            SendChannels::new(channel_size, endpoint.get_data_channel_max_bytes());

        let endpoint_connection = match endpoint.try_clone() {
            Ok(write_endpoint) => write_endpoint,
            Err(err) => {
                println!("Error while cloning endpoint: {:?}", err);
                {
                    let mut write_active_connections = active_connections.write();
                    if connection_type == PeerConnectionType::IN {
                        write_active_connections
                            .in_connection_queue
                            .retain(|addr| addr != endpoint.get_target_addr());
                    } else {
                        write_active_connections
                            .out_connection_queue
                            .retain(|addr| addr != endpoint.get_target_addr());
                    }
                    write_active_connections.remove_connection(&peer_id);
                }
                return;
            }
        };

         {
            let id: Id = context.get_peer_id();

            let mut write_active_connections = active_connections.write();
            if connection_type == PeerConnectionType::IN {
                write_active_connections
                    .in_connection_queue
                    .retain(|addr| addr != endpoint.get_target_addr());
            } else {
                write_active_connections
                    .out_connection_queue
                    .retain(|addr| addr != endpoint.get_target_addr());
            }
            // if peer_id == PeerId::from_public_key(self_keypair.get_public_key()) || !active_connections.write().confirm_connection(
            if peer_id == id || !write_active_connections.confirm_connection(
                peer_id.clone(),
                endpoint_connection,
                send_channels,
                connection_type,
                category_name,
                category_info
            ) {
                return;
            }
         }

        // SPAWN WRITING THREAD
        // https://github.com/crossbeam-rs/crossbeam/issues/288
        let write_thread_handle = std::thread::spawn({
            let write_peer_id = peer_id.clone();
            let write_active_connections = active_connections.clone();
            let mut write_endpoint = match endpoint.try_clone() {
                Ok(write_endpoint) => write_endpoint,
                Err(err) => {
                    println!("Error while cloning endpoint: {:?}", err);
                    {
                        let mut write_active_connections = write_active_connections.write();
                        write_active_connections.remove_connection(&write_peer_id);
                    }
                    return;
                }
            };
            move || loop {
                match high_write_rx.try_recv() {
                    Ok(queued) => {
                        if write_endpoint.send::<Id>(&queued.data).is_err() {
                            {
                                let mut write_active_connections = write_active_connections.write();
                                write_active_connections.remove_connection(&write_peer_id);
                            }
                            break;
                        }
                        continue;
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        return;
                    }
                }
                select! {
                    recv(peer_stop) -> _ => {
                        return;
                    }
                    recv(low_write_rx) -> msg => {
                        match msg {
                            Ok(queued) => {
                                if write_endpoint.send::<Id>(&queued.data).is_err() {
                                    {
                                        let mut write_active_connections = write_active_connections.write();
                                        write_active_connections.remove_connection(&write_peer_id);
                                    }
                                    break;
                                }
                            }
                            Err(_) => {
                                return;
                            }
                        }
                    }
                    recv(high_write_rx) -> msg => {
                        match msg {
                            Ok(queued) => {
                                if write_endpoint.send::<Id>(&queued.data).is_err() {
                                    {
                                        let mut write_active_connections =
                                            write_active_connections.write();
                                        write_active_connections.remove_connection(&write_peer_id);
                                    }
                                    break;
                                }
                            }
                            Err(_) => {
                                return;
                            }
                        }
                    }
                }
            }
        });
        // READER LOOP
        loop {

            match endpoint.receive::<Id>() {
                Ok(data) => {
                    if data.is_empty() {
                        // We arrive here in two cases:
                        // 1. When we shutdown the endpoint from the clone that is in the manager
                        // 2. When the other side closes the connection
                        // In the first case the peer will already be removed from `connections` and so the remove is useless
                        // but in the second case we need to remove it. We have no possibilities to know which case we are in
                        // so we just try to remove it and ignore the error if it's not there.
                        {
                            let mut write_active_connections = active_connections.write();
                            write_active_connections.remove_connection(&peer_id);
                        }
                        let _ = write_thread_handle.join();
                        return;
                    }
                    if let Err(err) = message_handler.handle(&data, &peer_id) {
                        println!("Error handling message: {:?}", err);
                        {
                            let mut write_active_connections = active_connections.write();
                            write_active_connections.remove_connection(&peer_id);
                        }
                    }
                }
                Err(e) => {
                    if e.error_type == PeerNetError::TimeOut {
                        continue;
                    }
                    {
                        let mut write_active_connections = active_connections.write();
                        write_active_connections.remove_connection(&peer_id);
                    }
                    return;
                }
            }
        }
    }).expect("Failed to spawn peer_thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bytes;

    impl MessagesSerializer<Vec<u8>> for Bytes {
        fn serialize(&self, message: &Vec<u8>, buffer: &mut Vec<u8>) -> PeerNetResult<()> {
            buffer.extend_from_slice(message);
            Ok(())
        }
    }

    #[test]
    fn the_bytes_that_wait_for_a_peer_are_bounded() {
        let (channels, low, high) = SendChannels::new(10, 100);
        let try_send = |size: usize, high| channels.try_send(&Bytes, vec![0; size], high);
        try_send(60, false).unwrap();
        try_send(40, true).unwrap();
        // both priorities count, and a refused message leaves nothing behind
        assert!(try_send(1, false).is_err());
        assert!(try_send(1, true).is_err());
        assert_eq!(channels.queued_bytes(), 100);
        assert_eq!((low.len(), high.len()), (1, 1));

        // a message counts until it is written, not only until it leaves the channel
        let writing = low.recv().unwrap();
        assert!(try_send(60, false).is_err());
        drop(writing);
        try_send(60, false).unwrap();
        drop((low.recv(), high.recv()));
        assert_eq!(channels.queued_bytes(), 0);

        // one larger than the limit goes alone
        try_send(500, true).unwrap();
        assert!(try_send(1, true).is_err());
        drop((channels, low, high));
    }

    #[test]
    fn a_full_channel_counts_no_bytes_for_the_message_it_refuses() {
        let (channels, low, _high) = SendChannels::new(1, usize::MAX);
        channels.try_send(&Bytes, vec![0; 5], false).unwrap();
        assert!(channels.try_send(&Bytes, vec![0; 7], false).is_err());
        assert_eq!(channels.queued_bytes(), 5);
        drop(low.recv());
        assert_eq!(channels.queued_bytes(), 0);
    }
}
