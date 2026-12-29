//! Listener-bound JPEG negotiation for IPC v2 image replies.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_bytes::Bytes;

use super::IpcResponse;

// Only the two JPEG fields consult this scope. It covers a single synchronous
// serialization, never a socket wait, another client, or registry accounting.
tokio::task_local! {
    static BINARY: ();
}

pub(super) struct Reply<'a> {
    pub response: &'a IpcResponse,
    pub binary: bool,
}

impl Serialize for Reply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.binary {
            BINARY.sync_scope((), || self.response.serialize(serializer))
        } else {
            self.response.serialize(serializer)
        }
    }
}

pub(crate) fn serialize<S: Serializer>(jpeg: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    if BINARY.try_with(|_| ()).is_ok() {
        Bytes::new(jpeg).serialize(serializer)
    } else {
        jpeg.serialize(serializer)
    }
}

// MessagePack can lend the BIN payload directly from the frame. Copy only
// once into the owned reply. Keep accepting legacy arrays, but never strings.
pub(crate) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Vec<u8>, D::Error> {
    struct Jpeg;

    impl<'de> de::Visitor<'de> for Jpeg {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JPEG bytes or a byte array")
        }

        fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
            Ok(bytes.to_vec())
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            Vec::deserialize(de::value::SeqAccessDeserializer::new(seq))
        }
    }

    if decoder.is_human_readable() {
        Vec::deserialize(decoder)
    } else {
        decoder.deserialize_bytes(Jpeg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::BlockOutcome,
        desktop::{ObservationRef, ObservationViewport, Rect, ViewId},
        host::{
            ExternalReply, HostObservation, ObserveResult, RequestState, SubmissionOutcome,
            SubmitReply,
        },
    };

    fn check(response: IpcResponse, count: usize) {
        let canonical = rmp_serde::to_vec_named(&response).unwrap();
        for binary in [true, false] {
            let wire = rmp_serde::to_vec_named(&Reply {
                response: &response,
                binary,
            })
            .unwrap();
            let marker = if binary { 0xc4 } else { 0x94 };
            let tags = wire
                .windows(7)
                .filter(|w| &w[..6] == b"\xa5image" && w[6] == marker);
            assert_eq!(tags.count(), count);
            assert_eq!(
                rmp_serde::from_slice::<IpcResponse>(&wire).unwrap(),
                response
            );
            assert_eq!(wire == canonical, !binary);
            assert_eq!(rmp_serde::to_vec_named(&response).unwrap(), canonical);
        }
    }

    #[test]
    fn jpeg_bin_v1_preserves_viewports_post_receipts_and_all_workflow_images() {
        let bounds = Rect {
            x: -16,
            y: 3,
            width: 16,
            height: 9,
        };
        let frame = |id| HostObservation {
            observation_id: id,
            #[cfg(any(all(test, unix), target_os = "macos"))]
            ocr: None,
            bounds,
            image: vec![0xff, 0xd8, id as u8, 0xd9],
            monitors: vec![],
            active_window: None,
            pointer: None,
        };
        let viewport = ObservationViewport {
            view_id: ViewId(7),
            source: ObservationRef {
                surface_id: 2,
                observation_id: 1.try_into().unwrap(),
            },
            source_bounds: bounds,
            source_raster: (16, 9),
            crop: Rect {
                x: 0,
                y: 0,
                ..bounds
            },
            delivered_raster: (16, 9),
            topology_revision: 5,
            layout_revision: 4,
            regions: vec![],
        };
        check(
            IpcResponse::External(ExternalReply::Image {
                result: ObserveResult::Full(frame(1)),
                viewport,
            }),
            1,
        );
        let reply = SubmitReply {
            observation: Some(frame(4)),
            outcome: SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 4 }),
            review_progress: None,
            review_metadata: None,
            observation_error: None,
        };
        check(IpcResponse::SubmittedWithOptions(reply.clone()), 1);
        check(
            IpcResponse::External(ExternalReply::Result(RequestState::Submitted(Box::new(
                reply.clone(),
            )))),
            1,
        );
        check(
            IpcResponse::External(ExternalReply::Workflow {
                reply: Box::new(reply),
                checkpoints: vec![(1, frame(1)), (2, frame(2)), (3, frame(3))],
            }),
            4,
        );
    }
}
