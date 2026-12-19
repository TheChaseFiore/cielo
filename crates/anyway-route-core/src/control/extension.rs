// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The extension object: what the standard class has no place for, the fine state of each
//! subscription and each send, the device's states, the re-pick of a send's address, each
//! subscription's receive counts, the event history, and what the engine sees on the network
//! (the streams announced, the devices found by DNS-SD, its own page). A hand-written class derived from OcaAgent, with a proprietary class ID.

use anyway_control_device::generated::{dispatch_oca_agent, OcaRoot};
use anyway_control_device::model::{
    ClassInfo, EventId, EventInfo, FieldDesc, Getter, MethodId, MethodInfo, OcaStatus, ParamInfo,
    PropertyId, PropertyInfo, StructDesc, TypeDesc, OCA_AGENT,
};
use anyway_control_device::ocp1::{Decode, DecodeError, Encode, EncodeError, Params, Reader};
use anyway_control_device::{impl_agent, AgentBase, Context, Object};

use std::sync::Arc;

use super::access::Access;
use super::host::{lock, Host, SharedHost};
use super::sending::{self, destination};
use super::transport::refused;
use super::Clock;
use crate::dropouts::Counts;
use crate::event_log::{LogEvent, EVENT_LOG_VERSION};
use crate::health::{identity_text, Alert, Grade};
use crate::history::Event;
use crate::network::{ClockRole, ClockState, Timestamping};
use crate::patch::{SendStream, Subscription};
use crate::resolve::{Fine, Flags, State};
use crate::send_state::{DeviceState, SendFine, SendState};

/// The organisation ID in the extension's class ID. A placeholder: not registered with the
/// IEEE, and chosen so that it cannot be anyone's (its group bit is set).
pub const ORGANISATION_ID: [u8; 3] = [0xFF, 0xFF, 0xFF];

/// The extension object's role and label.
pub const ROLE: &str = "Anyway Route";

pub const GET_STATES: MethodId = MethodId { level: 3, index: 1 };
pub const GET_HISTORY: MethodId = MethodId { level: 3, index: 2 };
pub const GET_SEND_STATES: MethodId = MethodId { level: 3, index: 3 };
pub const GET_DEVICE_STATES: MethodId = MethodId { level: 3, index: 4 };
/// RepickSendGroup(endpoint): a person gives a send a new address. Provisional.
pub const REPICK_SEND_GROUP: MethodId = MethodId { level: 3, index: 5 };
pub const PROP_STATES: PropertyId = PropertyId { level: 3, index: 1 };
pub const PROP_SEND_STATES: PropertyId = PropertyId { level: 3, index: 2 };
pub const PROP_DEVICE_STATES: PropertyId = PropertyId { level: 3, index: 3 };
pub const GET_COUNTERS: MethodId = MethodId { level: 3, index: 6 };
/// Read by GetCounters; never raised as PropertyChanged (it changes with every packet).
pub const PROP_COUNTERS: PropertyId = PropertyId { level: 3, index: 4 };
/// GetStreamsSeen(): every stream seen announced. Class version 3, Provisional.
pub const GET_STREAMS_SEEN: MethodId = MethodId { level: 3, index: 7 };
/// GetEngines(): the other AES70 devices found by DNS-SD. Class version 3, Provisional.
pub const GET_ENGINES: MethodId = MethodId { level: 3, index: 8 };
/// GetWebURL(): the engine's own page. Class version 3, Provisional.
pub const GET_WEB_URL: MethodId = MethodId { level: 3, index: 9 };
pub const PROP_STREAMS_SEEN: PropertyId = PropertyId { level: 3, index: 5 };
pub const PROP_ENGINES: PropertyId = PropertyId { level: 3, index: 6 };
/// Read by GetWebURL; never raised (set at each start of the AES70 server, before any session).
pub const PROP_WEB_URL: PropertyId = PropertyId { level: 3, index: 7 };
/// GetClock(): the engine's PTP clock. Class version 3, Provisional.
pub const GET_CLOCK: MethodId = MethodId {
    level: 3,
    index: 10,
};
/// Raised when the clock changes in more than its offset's and jitter's values.
pub const PROP_CLOCK: PropertyId = PropertyId { level: 3, index: 8 };
/// GetAlerts(): the alerts raised now. Class version 4, Provisional.
pub const GET_ALERTS: MethodId = MethodId {
    level: 3,
    index: 11,
};
/// Raised when an alert is raised or cleared.
pub const PROP_ALERTS: PropertyId = PropertyId { level: 3, index: 9 };
/// GetHealth(): the clock's and each subscription's health. Class version 4, Provisional.
pub const GET_HEALTH: MethodId = MethodId {
    level: 3,
    index: 12,
};
/// Read by GetHealth; never raised (it moves every second).
pub const PROP_HEALTH: PropertyId = PropertyId {
    level: 3,
    index: 10,
};
/// GetClockHistory(count): the clock's points, newest first. Class version 4, Provisional.
pub const GET_CLOCK_HISTORY: MethodId = MethodId {
    level: 3,
    index: 13,
};
/// GetEvents(count): the event log, newest first. Class version 4, Provisional.
pub const GET_EVENTS: MethodId = MethodId {
    level: 3,
    index: 14,
};
pub const EVENT_HISTORY_ADDED: EventId = EventId { level: 3, index: 1 };
/// One event of the event log, each time one is added. Class version 4, Provisional.
pub const EVENT_EVENT_ADDED: EventId = EventId { level: 3, index: 2 };
/// OcaRoot's SetLabel, refused: the extension's label is its role.
const SET_LABEL: MethodId = MethodId { level: 2, index: 2 };
/// The most one GetHistory answer carries, encoded: the newest lines that fit.
pub const HISTORY_ANSWER_MAX: usize = 256 * 1024;

/// OcaAgent's class ID fields, then the proprietary fields: a 65535 sentinel, then the reserved
/// byte (0) and the three organisation ID bytes packed into two 16-bit fields (the layout of
/// the model's OcaClassAuthorityID), then this class's index, 1. Provisional.
const fn class_id(org: [u8; 3]) -> [u16; 6] {
    let agent = OCA_AGENT.class_id;
    [
        agent[0],
        agent[1],
        0xFFFF,
        org[0] as u16,
        ((org[1] as u16) << 8) | org[2] as u16,
        1,
    ]
}

const CLASS_ID: [u16; 6] = class_id(ORGANISATION_ID);

static STATE: StructDesc = StructDesc {
    name: "AnywayRouteState",
    fields: &[
        FieldDesc {
            name: "EndpointID",
            ty: TypeDesc::U32,
        },
        FieldDesc {
            name: "FineState",
            ty: TypeDesc::U8,
        },
        FieldDesc {
            name: "Flags",
            ty: TypeDesc::BitSet,
        },
        FieldDesc {
            name: "StreamName",
            ty: TypeDesc::String,
        },
        FieldDesc {
            name: "Identity",
            ty: TypeDesc::String,
        },
        FieldDesc {
            name: "LastHeard",
            ty: TypeDesc::U64,
        },
        FieldDesc {
            name: "Delay",
            ty: TypeDesc::F32,
        },
    ],
};

static SEND_STATE: StructDesc = StructDesc {
    name: "AnywayRouteSendState",
    fields: &[
        FieldDesc {
            name: "EndpointID",
            ty: TypeDesc::U32,
        },
        FieldDesc {
            name: "FineState",
            ty: TypeDesc::U8,
        },
        FieldDesc {
            name: "Flags",
            ty: TypeDesc::BitSet,
        },
        FieldDesc {
            name: "StreamName",
            ty: TypeDesc::String,
        },
        FieldDesc {
            name: "Uid",
            ty: TypeDesc::String,
        },
        FieldDesc {
            name: "Destination",
            ty: TypeDesc::String,
        },
        FieldDesc {
            name: "Sent",
            ty: TypeDesc::U64,
        },
    ],
};

static DEVICE_STATE: StructDesc = StructDesc {
    name: "AnywayRouteDeviceState",
    fields: &[
        FieldDesc {
            name: "Code",
            ty: TypeDesc::U16,
        },
        FieldDesc {
            name: "Text",
            ty: TypeDesc::String,
        },
    ],
};

const fn u64_field(name: &'static str) -> FieldDesc {
    FieldDesc {
        name,
        ty: TypeDesc::U64,
    }
}

static COUNTS: StructDesc = StructDesc {
    name: "AnywayRouteCounts",
    fields: &[
        u64_field("Received"),
        u64_field("Lost"),
        u64_field("Late"),
        u64_field("Reordered"),
        u64_field("Resyncs"),
        u64_field("Dropouts"),
        u64_field("DropoutTime"),
    ],
};

static COUNTERS: StructDesc = StructDesc {
    name: "AnywayRouteCounters",
    fields: &[
        FieldDesc {
            name: "EndpointID",
            ty: TypeDesc::U32,
        },
        u64_field("ReceivingSince"),
        FieldDesc {
            name: "SinceReceiving",
            ty: TypeDesc::Struct(&COUNTS),
        },
        FieldDesc {
            name: "SinceStart",
            ty: TypeDesc::Struct(&COUNTS),
        },
    ],
};

const fn string_field(name: &'static str) -> FieldDesc {
    FieldDesc {
        name,
        ty: TypeDesc::String,
    }
}

static STREAM_SEEN: StructDesc = StructDesc {
    name: "AnywayRouteStreamSeen",
    fields: &[
        string_field("Name"),
        string_field("Origin"),
        u64_field("SessionID"),
        string_field("Host"),
        string_field("Destination"),
        FieldDesc {
            name: "Channels",
            ty: TypeDesc::U16,
        },
        string_field("Encoding"),
        FieldDesc {
            name: "SampleRate",
            ty: TypeDesc::U32,
        },
        FieldDesc {
            name: "PacketTime",
            ty: TypeDesc::U32,
        },
        FieldDesc {
            name: "Own",
            ty: TypeDesc::Bool,
        },
    ],
};

static ENGINE: StructDesc = StructDesc {
    name: "AnywayRouteEngine",
    fields: &[
        string_field("Name"),
        string_field("WebSocketURL"),
        string_field("Address"),
    ],
};

const fn field(name: &'static str, ty: TypeDesc) -> FieldDesc {
    FieldDesc { name, ty }
}

static CLOCK: StructDesc = StructDesc {
    name: "AnywayRouteClock",
    fields: &[
        field("Domain", TypeDesc::U8),
        field("Role", TypeDesc::U8),
        field("Locked", TypeDesc::Bool),
        field("Known", TypeDesc::BitSet),
        string_field("LeaderIdentity"),
        field("LeaderPriority1", TypeDesc::U8),
        field("LeaderClass", TypeDesc::U8),
        field("LeaderAccuracy", TypeDesc::U8),
        field("LeaderVariance", TypeDesc::U16),
        string_field("OwnIdentity"),
        field("OwnPriority1", TypeDesc::U8),
        field("OwnPriority2", TypeDesc::U8),
        field("OwnClass", TypeDesc::U8),
        field("OwnAccuracy", TypeDesc::U8),
        field("OwnVariance", TypeDesc::U16),
        field("Offset", TypeDesc::I64),
        field("Jitter", TypeDesc::I64),
        field("Steadiness", TypeDesc::U16),
        field("Timestamping", TypeDesc::U8),
    ],
};

static ALERT: StructDesc = StructDesc {
    name: "AnywayRouteAlert",
    fields: &[
        u64_field("Sequence"),
        field("Kind", TypeDesc::U8),
        field("Level", TypeDesc::U8),
        field("EndpointID", TypeDesc::U32),
        u64_field("Since"),
        string_field("Text"),
    ],
};

static LINK_HEALTH: StructDesc = StructDesc {
    name: "AnywayRouteLinkHealth",
    fields: &[
        field("EndpointID", TypeDesc::U32),
        field("Grade", TypeDesc::U8),
        field("Known", TypeDesc::BitSet),
        u64_field("Lost"),
        u64_field("Late"),
        u64_field("Resyncs"),
        u64_field("MissingSeconds"),
        field("Headroom", TypeDesc::F32),
        u64_field("MissingTotal"),
    ],
};

static HEALTH: StructDesc = StructDesc {
    name: "AnywayRouteHealth",
    fields: &[
        field("Known", TypeDesc::BitSet),
        field("PathDelay", TypeDesc::I64),
        field("OffsetMin", TypeDesc::I64),
        field("OffsetMax", TypeDesc::I64),
        field("JitterMin", TypeDesc::I64),
        field("JitterMax", TypeDesc::I64),
        u64_field("LeaderChanges"),
        field("Links", TypeDesc::List(&TypeDesc::Struct(&LINK_HEALTH))),
    ],
};

static CLOCK_POINT: StructDesc = StructDesc {
    name: "AnywayRouteClockPoint",
    fields: &[
        u64_field("Time"),
        field("Role", TypeDesc::U8),
        field("Locked", TypeDesc::Bool),
        field("Known", TypeDesc::BitSet),
        field("Offset", TypeDesc::I64),
        field("PathDelay", TypeDesc::I64),
        field("Jitter", TypeDesc::I64),
        string_field("Leader"),
    ],
};

static LOG_EVENT: StructDesc = StructDesc {
    name: "AnywayRouteEvent",
    fields: &[
        u64_field("Sequence"),
        u64_field("Time"),
        field("Version", TypeDesc::U8),
        field("Kind", TypeDesc::U16),
        field("EndpointID", TypeDesc::U32),
        string_field("Source"),
        string_field("Text"),
    ],
};

static HISTORY_LINE: StructDesc = StructDesc {
    name: "AnywayRouteHistoryLine",
    fields: &[
        FieldDesc {
            name: "Sequence",
            ty: TypeDesc::U64,
        },
        FieldDesc {
            name: "Time",
            ty: TypeDesc::U64,
        },
        FieldDesc {
            name: "EndpointID",
            ty: TypeDesc::U32,
        },
        FieldDesc {
            name: "Line",
            ty: TypeDesc::String,
        },
    ],
};

/// The extension's class: AnywayRouteSubscriptions, derived from OcaAgent.
pub static ANYWAY_ROUTE_SUBSCRIPTIONS: ClassInfo = ClassInfo {
    name: "AnywayRouteSubscriptions",
    class_id: &CLASS_ID,
    version: 4,
    parent: Some(&OCA_AGENT),
    is_abstract: false,
    deprecated: false,
    properties: &[
        PropertyInfo {
            name: "States",
            id: PROP_STATES,
            type_name: "Vec<AnywayRouteState>",
            ty: TypeDesc::List(&TypeDesc::Struct(&STATE)),
            deprecated: false,
            alias_of: None,
            // Read by GetStates (its one output); no method sets it.
            getter: Some(Getter {
                method: GET_STATES,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "SendStates",
            id: PROP_SEND_STATES,
            type_name: "Vec<AnywayRouteSendState>",
            ty: TypeDesc::List(&TypeDesc::Struct(&SEND_STATE)),
            deprecated: false,
            alias_of: None,
            getter: Some(Getter {
                method: GET_SEND_STATES,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "DeviceStates",
            id: PROP_DEVICE_STATES,
            type_name: "Vec<AnywayRouteDeviceState>",
            ty: TypeDesc::List(&TypeDesc::Struct(&DEVICE_STATE)),
            deprecated: false,
            alias_of: None,
            getter: Some(Getter {
                method: GET_DEVICE_STATES,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "Counters",
            id: PROP_COUNTERS,
            type_name: "Vec<AnywayRouteCounters>",
            ty: TypeDesc::List(&TypeDesc::Struct(&COUNTERS)),
            deprecated: false,
            alias_of: None,
            // Read by GetCounters; no method sets it, and it is not raised.
            getter: Some(Getter {
                method: GET_COUNTERS,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "StreamsSeen",
            id: PROP_STREAMS_SEEN,
            type_name: "Vec<AnywayRouteStreamSeen>",
            ty: TypeDesc::List(&TypeDesc::Struct(&STREAM_SEEN)),
            deprecated: false,
            alias_of: None,
            getter: Some(Getter {
                method: GET_STREAMS_SEEN,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "Engines",
            id: PROP_ENGINES,
            type_name: "Vec<AnywayRouteEngine>",
            ty: TypeDesc::List(&TypeDesc::Struct(&ENGINE)),
            deprecated: false,
            alias_of: None,
            getter: Some(Getter {
                method: GET_ENGINES,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "WebURL",
            id: PROP_WEB_URL,
            type_name: "String",
            ty: TypeDesc::String,
            deprecated: false,
            alias_of: None,
            // Read by GetWebURL; no method sets it, and it is not raised.
            getter: Some(Getter {
                method: GET_WEB_URL,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "Clock",
            id: PROP_CLOCK,
            type_name: "AnywayRouteClock",
            ty: TypeDesc::Struct(&CLOCK),
            deprecated: false,
            alias_of: None,
            getter: Some(Getter {
                method: GET_CLOCK,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "Alerts",
            id: PROP_ALERTS,
            type_name: "Vec<AnywayRouteAlert>",
            ty: TypeDesc::List(&TypeDesc::Struct(&ALERT)),
            deprecated: false,
            alias_of: None,
            getter: Some(Getter {
                method: GET_ALERTS,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
        PropertyInfo {
            name: "Health",
            id: PROP_HEALTH,
            type_name: "AnywayRouteHealth",
            ty: TypeDesc::Struct(&HEALTH),
            deprecated: false,
            alias_of: None,
            // Read by GetHealth; not raised.
            getter: Some(Getter {
                method: GET_HEALTH,
                value: 0,
                min: None,
                max: None,
            }),
            setter: None,
        },
    ],
    methods: &[
        MethodInfo {
            name: "GetStates",
            id: GET_STATES,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "States",
                type_name: "Vec<AnywayRouteState>",
                ty: TypeDesc::List(&TypeDesc::Struct(&STATE)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetHistory",
            id: GET_HISTORY,
            // Before is optional: without it, the newest lines.
            inputs: &[
                ParamInfo {
                    name: "Count",
                    type_name: "u16",
                    ty: TypeDesc::U16,
                },
                ParamInfo {
                    name: "Before",
                    type_name: "u64",
                    ty: TypeDesc::U64,
                },
            ],
            outputs: &[ParamInfo {
                name: "Lines",
                type_name: "Vec<AnywayRouteHistoryLine>",
                ty: TypeDesc::List(&TypeDesc::Struct(&HISTORY_LINE)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetSendStates",
            id: GET_SEND_STATES,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "SendStates",
                type_name: "Vec<AnywayRouteSendState>",
                ty: TypeDesc::List(&TypeDesc::Struct(&SEND_STATE)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetDeviceStates",
            id: GET_DEVICE_STATES,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "DeviceStates",
                type_name: "Vec<AnywayRouteDeviceState>",
                ty: TypeDesc::List(&TypeDesc::Struct(&DEVICE_STATE)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "RepickSendGroup",
            id: REPICK_SEND_GROUP,
            inputs: &[ParamInfo {
                name: "EndpointID",
                type_name: "u32",
                ty: TypeDesc::U32,
            }],
            outputs: &[ParamInfo {
                name: "Destination",
                type_name: "String",
                ty: TypeDesc::String,
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetCounters",
            id: GET_COUNTERS,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "Counters",
                type_name: "Vec<AnywayRouteCounters>",
                ty: TypeDesc::List(&TypeDesc::Struct(&COUNTERS)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetStreamsSeen",
            id: GET_STREAMS_SEEN,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "StreamsSeen",
                type_name: "Vec<AnywayRouteStreamSeen>",
                ty: TypeDesc::List(&TypeDesc::Struct(&STREAM_SEEN)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetEngines",
            id: GET_ENGINES,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "Engines",
                type_name: "Vec<AnywayRouteEngine>",
                ty: TypeDesc::List(&TypeDesc::Struct(&ENGINE)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetWebURL",
            id: GET_WEB_URL,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "WebURL",
                type_name: "String",
                ty: TypeDesc::String,
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetClock",
            id: GET_CLOCK,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "Clock",
                type_name: "AnywayRouteClock",
                ty: TypeDesc::Struct(&CLOCK),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetAlerts",
            id: GET_ALERTS,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "Alerts",
                type_name: "Vec<AnywayRouteAlert>",
                ty: TypeDesc::List(&TypeDesc::Struct(&ALERT)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetHealth",
            id: GET_HEALTH,
            inputs: &[],
            outputs: &[ParamInfo {
                name: "Health",
                type_name: "AnywayRouteHealth",
                ty: TypeDesc::Struct(&HEALTH),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetClockHistory",
            id: GET_CLOCK_HISTORY,
            inputs: &[ParamInfo {
                name: "Count",
                type_name: "u16",
                ty: TypeDesc::U16,
            }],
            outputs: &[ParamInfo {
                name: "Points",
                type_name: "Vec<AnywayRouteClockPoint>",
                ty: TypeDesc::List(&TypeDesc::Struct(&CLOCK_POINT)),
            }],
            deprecated: false,
            alias_of: None,
        },
        MethodInfo {
            name: "GetEvents",
            id: GET_EVENTS,
            inputs: &[ParamInfo {
                name: "Count",
                type_name: "u16",
                ty: TypeDesc::U16,
            }],
            outputs: &[ParamInfo {
                name: "Events",
                type_name: "Vec<AnywayRouteEvent>",
                ty: TypeDesc::List(&TypeDesc::Struct(&LOG_EVENT)),
            }],
            deprecated: false,
            alias_of: None,
        },
    ],
    events: &[
        EventInfo {
            name: "HistoryAdded",
            id: EVENT_HISTORY_ADDED,
            data_type_name: "AnywayRouteHistoryLine",
            data: TypeDesc::Struct(&HISTORY_LINE),
            deprecated: false,
            alias_of: None,
        },
        EventInfo {
            name: "EventAdded",
            id: EVENT_EVENT_ADDED,
            data_type_name: "AnywayRouteEvent",
            data: TypeDesc::Struct(&LOG_EVENT),
            deprecated: false,
            alias_of: None,
        },
    ],
};

/// One subscription's fine state, as GetStates and the States property carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct StateEntry {
    pub endpoint: u32,
    /// Disabled 0, Missing 1, Found 2, Receiving 3, Conflict 4, FormatMismatch 5,
    /// NoOutputDevice 6, NoOutputs 7.
    pub fine: u8,
    /// unit_replaced 1, renamed 2, clock_holdover 4, clock_changed 8, stream_clock 16,
    /// second_path_not_played 32, name_conflict 64, first_path_down 128, second_path_down 256,
    /// resyncing 512.
    pub flags: u16,
    pub name: String,
    /// Empty when not known.
    pub identity: String,
    /// When a packet was last heard, in milliseconds since 1970; 0 = never.
    pub last_heard_unix_ms: u64,
    /// The delay it plays at, in milliseconds; 0 = not known.
    pub delay_ms: f32,
}

/// One send's state, as GetSendStates and the SendStates property carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct SendStateEntry {
    pub endpoint: u32,
    /// Disabled 0, Sending 1, Opening 2, NeedsWired 3, NoNetwork 4, NoClock 5, NoSource 6,
    /// SourceMissing 7, Failed 8, Unsupported 9, Conflict 10 (the order of SendFine).
    pub fine: u8,
    /// high_latency 1, own_clock 2, packets_failing 4, serving_clock 8, name_taken 16.
    pub flags: u16,
    pub name: String,
    pub uid: String,
    /// "a.b.c.d:port"; in Conflict, the address another origin announces.
    pub destination: String,
    /// Packets sent since the send was last opened.
    pub sent: u64,
}

/// One state of the device as a whole, as GetDeviceStates and the DeviceStates property carry
/// it.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceStateEntry {
    /// 1 needs a wired network, 2 no input device; 16 to 19 are kept for the card.
    pub code: u16,
    pub text: String,
}

/// One subscription's receive counts, as GetCounters carries them. Read-only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CounterEntry {
    pub endpoint: u32,
    /// When it last began receiving, in milliseconds since 1970; 0 = never.
    pub receiving_since_unix_ms: u64,
    /// Since then, to when it stopped if it is not receiving now.
    pub since_receiving: Counts,
    /// Since the engine started.
    pub since_start: Counts,
}

/// One stream seen announced, as GetStreamsSeen and the StreamsSeen property carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamSeenEntry {
    /// Its session name (SDP `s=`).
    pub name: String,
    /// The address in its origin (SDP `o=`), `a.b.c.d`.
    pub origin: String,
    /// The session id in its origin.
    pub session_id: u64,
    /// The address the announcement was heard from, `a.b.c.d`.
    pub host: String,
    /// Where its audio goes, `a.b.c.d:port`.
    pub destination: String,
    pub channels: u16,
    /// As SDP names it: `L16`, `L24`, `L20`, `AM824`, `x.anyway-F32`.
    pub encoding: String,
    /// In hertz.
    pub sample_rate: u32,
    /// The audio in one packet, in microseconds.
    pub packet_time_us: u32,
    /// One of this engine's own sends.
    pub own: bool,
}

/// One AES70 device found by DNS-SD, as GetEngines and the Engines property carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineEntry {
    pub name: String,
    /// `ws://a.b.c.d:port/path`; empty when it offers none.
    pub ws_url: String,
    /// `a.b.c.d:port`, OCP.1 over TCP; empty when it offers none.
    pub address: String,
}

/// The engine's PTP clock, as GetClock and the Clock property carry it. A field whose bit in
/// `known` is clear reads 0 or empty: unknown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClockEntry {
    pub domain: u8,
    /// 0 no clock, 1 leading, 2 following, 3 alone.
    pub role: u8,
    pub locked: bool,
    /// 1 leader identity, 2 leader quality, 4 own identity, 8 own dataset, 16 offset,
    /// 32 jitter, 64 steadiness, 128 timestamping.
    pub known: u16,
    pub leader_identity: String,
    pub leader_priority1: u8,
    pub leader_class: u8,
    pub leader_accuracy: u8,
    pub leader_variance: u16,
    pub own_identity: String,
    pub own_priority1: u8,
    pub own_priority2: u8,
    pub own_class: u8,
    pub own_accuracy: u8,
    pub own_variance: u16,
    pub offset_ns: i64,
    pub jitter_ns: i64,
    pub steadiness: u16,
    /// 1 software, 2 hardware.
    pub timestamping: u8,
}

/// The Known bits of a clock state.
pub mod clock_known {
    pub const LEADER_IDENTITY: u16 = 1;
    pub const LEADER_QUALITY: u16 = 2;
    pub const OWN_IDENTITY: u16 = 4;
    pub const OWN_DATASET: u16 = 8;
    pub const OFFSET: u16 = 16;
    pub const JITTER: u16 = 32;
    pub const STEADINESS: u16 = 64;
    pub const TIMESTAMPING: u16 = 128;
}

/// One history line, as GetHistory and the HistoryAdded event carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub seq: u64,
    /// Milliseconds since 1970.
    pub unix_ms: u64,
    /// The subscription it is about; 0 = the engine.
    pub endpoint: u32,
    pub line: String,
}

/// One alert raised, as GetAlerts and the Alerts property carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct AlertEntry {
    pub seq: u64,
    /// 1 clock unlocked, 2 leader changed, 3 silence, 4 sync lost, 5 resyncing, 6 margin low.
    pub kind: u8,
    /// 1 warn, 2 fail.
    pub level: u8,
    /// The subscription; 0 = the engine.
    pub endpoint: u32,
    /// When it was raised, in milliseconds since 1970.
    pub since_unix_ms: u64,
    pub text: String,
}

/// One subscription's health, in GetHealth. A field whose bit in `known` is clear reads 0.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkHealthEntry {
    pub endpoint: u32,
    /// 0 off (disabled), 1 OK, 2 warn, 3 fail; 0 too before its first point.
    pub grade: u8,
    /// 1 headroom.
    pub known: u16,
    /// Over the last minute.
    pub lost: u64,
    pub late: u64,
    pub resyncs: u64,
    pub missing_seconds: u64,
    /// The tightest over the last 10 s, in ms.
    pub headroom_ms: f32,
    /// Times it went missing since the engine started.
    pub missing_total: u64,
}

/// The health, as GetHealth carries it. A field whose bit in `known` is clear reads 0.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HealthEntry {
    /// 1 path delay, 2 offset range, 4 jitter range.
    pub known: u16,
    pub path_delay_ns: i64,
    pub offset_min_ns: i64,
    pub offset_max_ns: i64,
    pub jitter_min_ns: i64,
    pub jitter_max_ns: i64,
    pub leader_changes: u64,
    /// One per subscription, in the order of GetStates.
    pub links: Vec<LinkHealthEntry>,
}

/// One point of the clock's history, in GetClockHistory.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClockPointEntry {
    pub unix_ms: u64,
    /// As the clock state's.
    pub role: u8,
    pub locked: bool,
    /// 1 offset, 2 path delay, 4 jitter, 8 leader.
    pub known: u16,
    pub offset_ns: i64,
    pub path_delay_ns: i64,
    pub jitter_ns: i64,
    pub leader: String,
}

/// One event of the event log, as GetEvents and the EventAdded event carry it.
#[derive(Clone, Debug, PartialEq)]
pub struct EventEntry {
    pub seq: u64,
    pub unix_ms: u64,
    /// The version of the kinds' numbering (`event_log::EVENT_LOG_VERSION`).
    pub version: u8,
    /// 1 engine started, 2 engine stopping, 3 route changed, 4 leader changed, 5 alert raised,
    /// 6 alert cleared (version 1).
    pub kind: u16,
    pub endpoint: u32,
    /// Who made it: `aes70`, `patch-file`, `engine`.
    pub source: String,
    pub text: String,
}

impl Encode for AlertEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.seq.encode(out)?;
        self.kind.encode(out)?;
        self.level.encode(out)?;
        self.endpoint.encode(out)?;
        self.since_unix_ms.encode(out)?;
        self.text.encode(out)
    }
}

impl Decode for AlertEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(AlertEntry {
            seq: Decode::decode(r)?,
            kind: Decode::decode(r)?,
            level: Decode::decode(r)?,
            endpoint: Decode::decode(r)?,
            since_unix_ms: Decode::decode(r)?,
            text: Decode::decode(r)?,
        })
    }
}

impl Encode for LinkHealthEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.endpoint.encode(out)?;
        self.grade.encode(out)?;
        self.known.encode(out)?;
        self.lost.encode(out)?;
        self.late.encode(out)?;
        self.resyncs.encode(out)?;
        self.missing_seconds.encode(out)?;
        self.headroom_ms.encode(out)?;
        self.missing_total.encode(out)
    }
}

impl Decode for LinkHealthEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(LinkHealthEntry {
            endpoint: Decode::decode(r)?,
            grade: Decode::decode(r)?,
            known: Decode::decode(r)?,
            lost: Decode::decode(r)?,
            late: Decode::decode(r)?,
            resyncs: Decode::decode(r)?,
            missing_seconds: Decode::decode(r)?,
            headroom_ms: Decode::decode(r)?,
            missing_total: Decode::decode(r)?,
        })
    }
}

impl Encode for HealthEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.known.encode(out)?;
        self.path_delay_ns.encode(out)?;
        self.offset_min_ns.encode(out)?;
        self.offset_max_ns.encode(out)?;
        self.jitter_min_ns.encode(out)?;
        self.jitter_max_ns.encode(out)?;
        self.leader_changes.encode(out)?;
        self.links.encode(out)
    }
}

impl Decode for HealthEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(HealthEntry {
            known: Decode::decode(r)?,
            path_delay_ns: Decode::decode(r)?,
            offset_min_ns: Decode::decode(r)?,
            offset_max_ns: Decode::decode(r)?,
            jitter_min_ns: Decode::decode(r)?,
            jitter_max_ns: Decode::decode(r)?,
            leader_changes: Decode::decode(r)?,
            links: Decode::decode(r)?,
        })
    }
}

impl Encode for ClockPointEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.unix_ms.encode(out)?;
        self.role.encode(out)?;
        self.locked.encode(out)?;
        self.known.encode(out)?;
        self.offset_ns.encode(out)?;
        self.path_delay_ns.encode(out)?;
        self.jitter_ns.encode(out)?;
        self.leader.encode(out)
    }
}

impl Decode for ClockPointEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(ClockPointEntry {
            unix_ms: Decode::decode(r)?,
            role: Decode::decode(r)?,
            locked: Decode::decode(r)?,
            known: Decode::decode(r)?,
            offset_ns: Decode::decode(r)?,
            path_delay_ns: Decode::decode(r)?,
            jitter_ns: Decode::decode(r)?,
            leader: Decode::decode(r)?,
        })
    }
}

impl Encode for EventEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.seq.encode(out)?;
        self.unix_ms.encode(out)?;
        self.version.encode(out)?;
        self.kind.encode(out)?;
        self.endpoint.encode(out)?;
        self.source.encode(out)?;
        self.text.encode(out)
    }
}

impl Decode for EventEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(EventEntry {
            seq: Decode::decode(r)?,
            unix_ms: Decode::decode(r)?,
            version: Decode::decode(r)?,
            kind: Decode::decode(r)?,
            endpoint: Decode::decode(r)?,
            source: Decode::decode(r)?,
            text: Decode::decode(r)?,
        })
    }
}

impl Encode for StateEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.endpoint.encode(out)?;
        self.fine.encode(out)?;
        self.flags.encode(out)?;
        self.name.encode(out)?;
        self.identity.encode(out)?;
        self.last_heard_unix_ms.encode(out)?;
        self.delay_ms.encode(out)
    }
}

impl Decode for StateEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(StateEntry {
            endpoint: Decode::decode(r)?,
            fine: Decode::decode(r)?,
            flags: Decode::decode(r)?,
            name: Decode::decode(r)?,
            identity: Decode::decode(r)?,
            last_heard_unix_ms: Decode::decode(r)?,
            delay_ms: Decode::decode(r)?,
        })
    }
}

impl Encode for SendStateEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.endpoint.encode(out)?;
        self.fine.encode(out)?;
        self.flags.encode(out)?;
        self.name.encode(out)?;
        self.uid.encode(out)?;
        self.destination.encode(out)?;
        self.sent.encode(out)
    }
}

impl Decode for SendStateEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(SendStateEntry {
            endpoint: Decode::decode(r)?,
            fine: Decode::decode(r)?,
            flags: Decode::decode(r)?,
            name: Decode::decode(r)?,
            uid: Decode::decode(r)?,
            destination: Decode::decode(r)?,
            sent: Decode::decode(r)?,
        })
    }
}

impl Encode for DeviceStateEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.code.encode(out)?;
        self.text.encode(out)
    }
}

impl Decode for DeviceStateEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(DeviceStateEntry {
            code: Decode::decode(r)?,
            text: Decode::decode(r)?,
        })
    }
}

/// Received, lost, late, reordered, resyncs, dropouts, dropout time (ms): seven u64.
fn encode_counts(c: &Counts, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    for value in [
        c.received,
        c.lost,
        c.late,
        c.reordered,
        c.resyncs,
        c.dropouts,
        c.dropout_ms,
    ] {
        value.encode(out)?;
    }
    Ok(())
}

fn decode_counts(r: &mut Reader<'_>) -> Result<Counts, DecodeError> {
    Ok(Counts {
        received: Decode::decode(r)?,
        lost: Decode::decode(r)?,
        late: Decode::decode(r)?,
        reordered: Decode::decode(r)?,
        resyncs: Decode::decode(r)?,
        dropouts: Decode::decode(r)?,
        dropout_ms: Decode::decode(r)?,
    })
}

impl Encode for CounterEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.endpoint.encode(out)?;
        self.receiving_since_unix_ms.encode(out)?;
        encode_counts(&self.since_receiving, out)?;
        encode_counts(&self.since_start, out)
    }
}

impl Decode for CounterEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(CounterEntry {
            endpoint: Decode::decode(r)?,
            receiving_since_unix_ms: Decode::decode(r)?,
            since_receiving: decode_counts(r)?,
            since_start: decode_counts(r)?,
        })
    }
}

impl Encode for StreamSeenEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.name.encode(out)?;
        self.origin.encode(out)?;
        self.session_id.encode(out)?;
        self.host.encode(out)?;
        self.destination.encode(out)?;
        self.channels.encode(out)?;
        self.encoding.encode(out)?;
        self.sample_rate.encode(out)?;
        self.packet_time_us.encode(out)?;
        self.own.encode(out)
    }
}

impl Decode for StreamSeenEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(StreamSeenEntry {
            name: Decode::decode(r)?,
            origin: Decode::decode(r)?,
            session_id: Decode::decode(r)?,
            host: Decode::decode(r)?,
            destination: Decode::decode(r)?,
            channels: Decode::decode(r)?,
            encoding: Decode::decode(r)?,
            sample_rate: Decode::decode(r)?,
            packet_time_us: Decode::decode(r)?,
            own: Decode::decode(r)?,
        })
    }
}

impl Encode for EngineEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.name.encode(out)?;
        self.ws_url.encode(out)?;
        self.address.encode(out)
    }
}

impl Decode for EngineEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(EngineEntry {
            name: Decode::decode(r)?,
            ws_url: Decode::decode(r)?,
            address: Decode::decode(r)?,
        })
    }
}

impl Encode for ClockEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.domain.encode(out)?;
        self.role.encode(out)?;
        self.locked.encode(out)?;
        self.known.encode(out)?;
        self.leader_identity.encode(out)?;
        self.leader_priority1.encode(out)?;
        self.leader_class.encode(out)?;
        self.leader_accuracy.encode(out)?;
        self.leader_variance.encode(out)?;
        self.own_identity.encode(out)?;
        self.own_priority1.encode(out)?;
        self.own_priority2.encode(out)?;
        self.own_class.encode(out)?;
        self.own_accuracy.encode(out)?;
        self.own_variance.encode(out)?;
        self.offset_ns.encode(out)?;
        self.jitter_ns.encode(out)?;
        self.steadiness.encode(out)?;
        self.timestamping.encode(out)
    }
}

impl Decode for ClockEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(ClockEntry {
            domain: Decode::decode(r)?,
            role: Decode::decode(r)?,
            locked: Decode::decode(r)?,
            known: Decode::decode(r)?,
            leader_identity: Decode::decode(r)?,
            leader_priority1: Decode::decode(r)?,
            leader_class: Decode::decode(r)?,
            leader_accuracy: Decode::decode(r)?,
            leader_variance: Decode::decode(r)?,
            own_identity: Decode::decode(r)?,
            own_priority1: Decode::decode(r)?,
            own_priority2: Decode::decode(r)?,
            own_class: Decode::decode(r)?,
            own_accuracy: Decode::decode(r)?,
            own_variance: Decode::decode(r)?,
            offset_ns: Decode::decode(r)?,
            jitter_ns: Decode::decode(r)?,
            steadiness: Decode::decode(r)?,
            timestamping: Decode::decode(r)?,
        })
    }
}

impl Encode for HistoryEntry {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.seq.encode(out)?;
        self.unix_ms.encode(out)?;
        self.endpoint.encode(out)?;
        self.line.encode(out)
    }
}

impl Decode for HistoryEntry {
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(HistoryEntry {
            seq: Decode::decode(r)?,
            unix_ms: Decode::decode(r)?,
            endpoint: Decode::decode(r)?,
            line: Decode::decode(r)?,
        })
    }
}

fn fine_number(fine: Fine) -> u8 {
    match fine {
        Fine::Disabled => 0,
        Fine::Missing => 1,
        Fine::Found => 2,
        Fine::Receiving => 3,
        Fine::Conflict => 4,
        Fine::FormatMismatch => 5,
        Fine::NoOutputDevice => 6,
        Fine::NoOutputs => 7,
    }
}

fn flag_bits(f: &Flags) -> u16 {
    [
        f.unit_replaced,
        f.renamed,
        f.clock_holdover,
        f.clock_changed,
        f.stream_clock,
        f.second_path_not_played,
        f.name_conflict,
        f.first_path_down,
        f.second_path_down,
        f.resyncing,
    ]
    .iter()
    .enumerate()
    .filter(|(_, on)| **on)
    .fold(0, |bits, (i, _)| bits | 1 << i)
}

/// A subscription's entry; one with no state yet reads as Missing.
pub fn state_entry(s: &Subscription, state: Option<&State>) -> StateEntry {
    StateEntry {
        endpoint: s.id,
        fine: fine_number(state.map_or(Fine::Missing, |st| st.fine)),
        flags: state.map_or(0, |st| flag_bits(&st.flags)),
        name: s.name.clone(),
        identity: s.identity.clone().unwrap_or_default(),
        last_heard_unix_ms: state.and_then(|st| st.last_heard_unix_ms).unwrap_or(0),
        delay_ms: state.and_then(|st| st.delay_ms).unwrap_or(0.0),
    }
}

pub(super) fn states(core: &dyn Host) -> Vec<StateEntry> {
    core.patch()
        .subscriptions
        .iter()
        .map(|s| state_entry(s, core.state(s.id)))
        .collect()
}

/// A send's entry; one with no state yet reads as NoNetwork, as the send machine starts.
pub fn send_state_entry(s: &SendStream, state: Option<&SendState>) -> SendStateEntry {
    SendStateEntry {
        endpoint: s.id,
        fine: sending::fine_number(state.map_or(SendFine::NoNetwork, |st| st.fine)),
        flags: state.map_or(0, |st| sending::flag_bits(&st.flags)),
        name: s.name.clone(),
        uid: s.uid.clone(),
        destination: destination(s),
        sent: state.map_or(0, |st| st.counters[0]),
    }
}

pub(super) fn send_states(core: &dyn Host) -> Vec<SendStateEntry> {
    core.patch()
        .sends
        .iter()
        .map(|s| send_state_entry(s, core.send_state(s.id)))
        .collect()
}

/// The text a device state is shown with.
fn device_text(d: DeviceState) -> &'static str {
    match d {
        DeviceState::NeedsWiredNetwork => "needs a wired network",
        DeviceState::NoInputDevice => "no input device",
    }
}

pub(super) fn device_states(core: &dyn Host) -> Vec<DeviceStateEntry> {
    core.device_states()
        .iter()
        .map(|&d| DeviceStateEntry {
            code: d.code(),
            text: device_text(d).to_string(),
        })
        .collect()
}

/// Every stream seen announced, in the host's order.
pub(super) fn streams_seen(core: &dyn Host) -> Vec<StreamSeenEntry> {
    core.streams_seen()
        .into_iter()
        .map(|(s, own)| StreamSeenEntry {
            name: s.name,
            origin: s.origin.to_string(),
            session_id: s.session_id,
            host: s.host.to_string(),
            destination: format!("{}:{}", s.destination, s.port),
            channels: s.channels,
            encoding: s.encoding.to_string(),
            sample_rate: s.sample_rate,
            packet_time_us: s.packet_time_us,
            own,
        })
        .collect()
}

/// The other AES70 devices found by DNS-SD, in the host's order.
pub(super) fn engines(core: &dyn Host) -> Vec<EngineEntry> {
    core.engines()
        .iter()
        .map(|e| EngineEntry {
            name: e.name.clone(),
            ws_url: e.ws_url.clone(),
            address: e.address.clone(),
        })
        .collect()
}

/// A clock state as the extension carries it: unknown fields 0 or empty, their bits clear.
pub fn clock_entry(c: &ClockState) -> ClockEntry {
    use clock_known as k;
    let mut e = ClockEntry {
        domain: c.domain,
        role: role_number(c.role),
        locked: c.locked,
        ..ClockEntry::default()
    };
    if let Some(id) = &c.leader {
        e.known |= k::LEADER_IDENTITY;
        e.leader_identity = id.clone();
    }
    if let Some(q) = c.leader_quality {
        e.known |= k::LEADER_QUALITY;
        (e.leader_priority1, e.leader_class) = (q.priority1, q.class);
        (e.leader_accuracy, e.leader_variance) = (q.accuracy, q.variance);
    }
    if let Some(id) = &c.own_identity {
        e.known |= k::OWN_IDENTITY;
        e.own_identity = id.clone();
    }
    if let Some(d) = c.own_dataset {
        e.known |= k::OWN_DATASET;
        (e.own_priority1, e.own_priority2) = (d.quality.priority1, d.priority2);
        (e.own_class, e.own_accuracy) = (d.quality.class, d.quality.accuracy);
        e.own_variance = d.quality.variance;
    }
    if let Some(ns) = c.offset_ns {
        e.known |= k::OFFSET;
        e.offset_ns = ns;
    }
    if let Some(ns) = c.jitter_ns {
        e.known |= k::JITTER;
        e.jitter_ns = ns;
    }
    if let Some(v) = c.steadiness {
        e.known |= k::STEADINESS;
        e.steadiness = v;
    }
    if let Some(t) = c.timestamping {
        e.known |= k::TIMESTAMPING;
        e.timestamping = match t {
            Timestamping::Software => 1,
            Timestamping::Hardware => 2,
        };
    }
    e
}

/// The host's clock; one that says none reads as no clock in domain 0.
pub(super) fn clock(core: &dyn Host) -> ClockEntry {
    core.clock()
        .map(clock_entry)
        .unwrap_or_else(|| clock_entry(&ClockState::none(0)))
}

fn role_number(r: ClockRole) -> u8 {
    match r {
        ClockRole::None => 0,
        ClockRole::Leading => 1,
        ClockRole::Following => 2,
        ClockRole::Alone => 3,
    }
}

/// The alerts raised now, oldest first.
pub(super) fn alerts(core: &dyn Host) -> Vec<AlertEntry> {
    core.health()
        .map(|h| h.alerts().iter().map(alert_entry).collect())
        .unwrap_or_default()
}

pub fn alert_entry(a: &Alert) -> AlertEntry {
    AlertEntry {
        seq: a.seq,
        kind: a.kind.number(),
        level: a.level().number(),
        endpoint: a.endpoint,
        since_unix_ms: a.since_unix_ms,
        text: a.text.clone(),
    }
}

/// The health: the clock's summary, and one entry per subscription in the patch's order.
pub(super) fn health(core: &dyn Host) -> HealthEntry {
    let Some(h) = core.health() else {
        return HealthEntry::default();
    };
    let c = h.clock_summary();
    let mut e = HealthEntry {
        leader_changes: c.leader_changes,
        ..HealthEntry::default()
    };
    if let Some(d) = c.path_delay_ns {
        e.known |= 1;
        e.path_delay_ns = d;
    }
    if let Some((lo, hi)) = c.offset_range_ns {
        e.known |= 2;
        (e.offset_min_ns, e.offset_max_ns) = (lo, hi);
    }
    if let Some((lo, hi)) = c.jitter_range_ns {
        e.known |= 4;
        (e.jitter_min_ns, e.jitter_max_ns) = (lo, hi);
    }
    e.links = core
        .patch()
        .subscriptions
        .iter()
        .map(|s| {
            let l = h.link_summary(s.id).unwrap_or_default();
            LinkHealthEntry {
                endpoint: s.id,
                grade: l.grade.map_or(0, Grade::number),
                known: u16::from(l.headroom_ms.is_some()),
                lost: l.lost,
                late: l.late,
                resyncs: l.resyncs,
                missing_seconds: l.missing_s,
                headroom_ms: l.headroom_ms.unwrap_or(0.0) as f32,
                missing_total: l.missing_total,
            }
        })
        .collect();
    e
}

/// Up to `count` points of the clock's history, newest first.
fn clock_history(core: &dyn Host, count: u16) -> Vec<ClockPointEntry> {
    let Some(h) = core.health() else {
        return Vec::new();
    };
    h.clock_history()
        .take(usize::from(count))
        .map(|p| {
            let mut e = ClockPointEntry {
                unix_ms: p.unix_ms,
                role: role_number(p.role),
                locked: p.locked,
                ..ClockPointEntry::default()
            };
            if let Some(v) = p.offset_ns {
                e.known |= 1;
                e.offset_ns = v;
            }
            if let Some(v) = p.path_delay_ns {
                e.known |= 2;
                e.path_delay_ns = v;
            }
            if let Some(v) = p.jitter_ns {
                e.known |= 4;
                e.jitter_ns = v;
            }
            if let Some(l) = &p.leader {
                e.known |= 8;
                e.leader = identity_text(l);
            }
            e
        })
        .collect()
}

pub fn event_entry(e: &LogEvent) -> EventEntry {
    EventEntry {
        seq: e.seq,
        unix_ms: e.unix_ms,
        version: EVENT_LOG_VERSION,
        kind: e.kind.number(),
        endpoint: e.endpoint,
        source: e.source.as_str().to_string(),
        text: e.kind.text(),
    }
}

/// Up to `count` events, newest first.
fn events(core: &dyn Host, count: u16) -> Vec<EventEntry> {
    core.events()
        .map(|l| l.newest(usize::from(count)).map(event_entry).collect())
        .unwrap_or_default()
}

/// Every subscription's counts; one never counted reads all zero.
fn counters(core: &dyn Host) -> Vec<CounterEntry> {
    core.patch()
        .subscriptions
        .iter()
        .map(|s| {
            let c = core.counters(s.id).unwrap_or_default();
            CounterEntry {
                endpoint: s.id,
                receiving_since_unix_ms: c.receiving_since_unix_ms.unwrap_or(0),
                since_receiving: c.since_receiving,
                since_start: c.since_start,
            }
        })
        .collect()
}

/// Up to `count` lines older than sequence number `before`, newest first, as many as fit in
/// HISTORY_ANSWER_MAX encoded; a caller pages back with the oldest one's sequence number.
fn history_page(core: &dyn Host, count: u16, before: u64) -> Vec<HistoryEntry> {
    // The list's count, then each line: sequence, time, endpoint, and the text with its length.
    let mut size = 2;
    core.history()
        .newest(usize::MAX)
        .iter()
        .filter(|e| e.seq < before)
        .take(usize::from(count))
        .map(history_entry)
        .take_while(|e| {
            size += 8 + 8 + 4 + 2 + e.line.len();
            size <= HISTORY_ANSWER_MAX
        })
        .collect()
}

pub(super) fn history_entry(e: &Event) -> HistoryEntry {
    HistoryEntry {
        seq: e.seq,
        unix_ms: e.unix_ms,
        endpoint: e.subscription,
        line: e.line.clone(),
    }
}

/// What the extension shows that announce may raise: the subscriptions' states, the sends'
/// and the device's, the streams seen and the devices found. None is "unchanged, not looked
/// at".
#[derive(Default)]
pub(super) struct Shown {
    pub states: Option<Vec<StateEntry>>,
    pub sends: Option<Vec<SendStateEntry>>,
    pub device: Option<Vec<DeviceStateEntry>>,
    pub seen: Option<Vec<StreamSeenEntry>>,
    pub engines: Option<Vec<EngineEntry>>,
    pub clock: Option<ClockEntry>,
    pub alerts: Option<Vec<AlertEntry>>,
}

impl Shown {
    pub(super) fn of(core: &dyn Host) -> Shown {
        Shown {
            states: Some(states(core)),
            sends: Some(send_states(core)),
            device: Some(device_states(core)),
            seen: Some(streams_seen(core)),
            engines: Some(engines(core)),
            clock: Some(clock(core)),
            alerts: Some(alerts(core)),
        }
    }
}

pub struct Extension {
    base: AgentBase,
    core: SharedHost,
    clock: Clock,
    /// Asked before every edit.
    access: Arc<dyn Access>,
    /// The values as last raised (or as they were when the object was made, which a controller
    /// reads), so that a change already told is not told again.
    told: Shown,
    /// The sequence number of the last history line raised.
    told_seq: u64,
    /// The sequence number of the last event of the event log raised.
    told_event: u64,
    /// Asks for an announce at once (see `serve`); None until served.
    wake: Option<Waker>,
}

/// Asks for `announce` to run.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

impl Extension {
    pub(super) fn new(core: SharedHost, clock: Clock, access: Arc<dyn Access>) -> Extension {
        let told = Shown::of(&*lock(&core));
        Extension {
            base: AgentBase::new(ROLE),
            core,
            clock,
            access,
            told,
            told_seq: 0,
            told_event: 0,
            wake: None,
        }
    }

    /// What a re-pick calls to have the transport's endpoints raised at once.
    pub fn set_wake(&mut self, wake: Waker) {
        self.wake = Some(wake);
    }

    /// The sequence number of the last history line announced.
    pub(super) fn told_seq(&self) -> u64 {
        self.told_seq
    }

    /// The sequence number of the last event announced.
    pub(super) fn told_event(&self) -> u64 {
        self.told_event
    }

    /// Raises what changed since it was last told: called by announce, outside the core's lock.
    pub(super) fn tell(
        &mut self,
        cx: &mut Context<'_>,
        shown: Shown,
        (lines, events): (Vec<HistoryEntry>, Vec<EventEntry>),
    ) {
        if let Some(states) = shown
            .states
            .filter(|s| self.told.states.as_ref() != Some(s))
        {
            cx.property_changed(PROP_STATES, &states);
            self.told.states = Some(states);
        }
        if let Some(sends) = shown.sends {
            self.tell_sends(cx, sends);
        }
        if let Some(device) = shown
            .device
            .filter(|d| self.told.device.as_ref() != Some(d))
        {
            cx.property_changed(PROP_DEVICE_STATES, &device);
            self.told.device = Some(device);
        }
        if let Some(seen) = shown.seen.filter(|s| self.told.seen.as_ref() != Some(s)) {
            cx.property_changed(PROP_STREAMS_SEEN, &seen);
            self.told.seen = Some(seen);
        }
        if let Some(engines) = shown
            .engines
            .filter(|e| self.told.engines.as_ref() != Some(e))
        {
            cx.property_changed(PROP_ENGINES, &engines);
            self.told.engines = Some(engines);
        }
        // The host says when the clock changed in more than its measured values; that is told.
        if let Some(clock) = shown.clock {
            cx.property_changed(PROP_CLOCK, &clock);
            self.told.clock = Some(clock);
        }
        if let Some(alerts) = shown
            .alerts
            .filter(|a| self.told.alerts.as_ref() != Some(a))
        {
            cx.property_changed(PROP_ALERTS, &alerts);
            self.told.alerts = Some(alerts);
        }
        for line in lines {
            cx.event(EVENT_HISTORY_ADDED, &line);
            self.told_seq = self.told_seq.max(line.seq);
        }
        for event in events {
            cx.event(EVENT_EVENT_ADDED, &event);
            self.told_event = self.told_event.max(event.seq);
        }
    }
}

impl Extension {
    fn tell_sends(&mut self, cx: &mut Context<'_>, sends: Vec<SendStateEntry>) {
        if self.told.sends.as_ref() != Some(&sends) {
            cx.property_changed(PROP_SEND_STATES, &sends);
            self.told.sends = Some(sends);
        }
    }

    /// A person re-picks a send's group (Core::repick_send_group); answers the new destination.
    /// The send states are raised at once; the transport's endpoints by the announce it wakes.
    fn repick(&mut self, cx: &mut Context<'_>, endpoint: u32) -> Result<String, OcaStatus> {
        self.access.edit(cx.session())?;
        let (now_ms, unix_ms) = (self.clock)();
        let (at, sends) = {
            let mut core = lock(&self.core);
            if core.patch().send(endpoint).is_none() {
                return Err(OcaStatus::ParameterOutOfRange);
            }
            core.repick_send_group(now_ms, unix_ms, endpoint)
                .map_err(refused)?;
            let s = core.patch().send(endpoint).ok_or(OcaStatus::DeviceError)?;
            (destination(s), send_states(&*core))
        };
        self.tell_sends(cx, sends);
        // The endpoints are the transport's to raise, and an object raises only its own
        // events: the announcer raises them as soon as this call is answered.
        if let Some(wake) = &self.wake {
            wake();
        }
        Ok(at)
    }
}

/// Writes one output; DeviceError, with out as it was, when it does not encode.
fn output<T: Encode>(out: &mut Vec<u8>, value: &T) -> Result<u8, OcaStatus> {
    let start = out.len();
    match value.encode(out) {
        Ok(()) => Ok(1),
        Err(_) => {
            out.truncate(start);
            Err(OcaStatus::DeviceError)
        }
    }
}

impl OcaRoot for Extension {}
impl_agent!(Extension, base);

impl Object for Extension {
    fn class(&self) -> &'static ClassInfo {
        &ANYWAY_ROUTE_SUBSCRIPTIONS
    }

    fn dispatch(
        &mut self,
        cx: &mut Context<'_>,
        method: MethodId,
        param_count: u8,
        params: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<u8, OcaStatus> {
        match method {
            GET_STATES => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let states = states(&*lock(&self.core));
                output(out, &states)
            }
            GET_HISTORY => {
                let (count, before) = match param_count {
                    2 => <(u16, u64) as Params>::decode_params(param_count, params),
                    _ => <(u16,) as Params>::decode_params(param_count, params)
                        .map(|(count,)| (count, u64::MAX)),
                }
                .map_err(|_| OcaStatus::ParameterError)?;
                let lines = history_page(&*lock(&self.core), count, before);
                output(out, &lines)
            }
            GET_SEND_STATES => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let states = send_states(&*lock(&self.core));
                output(out, &states)
            }
            GET_DEVICE_STATES => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let states = device_states(&*lock(&self.core));
                output(out, &states)
            }
            REPICK_SEND_GROUP => {
                let (endpoint,) = <(u32,) as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let at = self.repick(cx, endpoint)?;
                output(out, &at)
            }
            GET_COUNTERS => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let counters = counters(&*lock(&self.core));
                output(out, &counters)
            }
            GET_STREAMS_SEEN => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let seen = streams_seen(&*lock(&self.core));
                output(out, &seen)
            }
            GET_ENGINES => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let engines = engines(&*lock(&self.core));
                output(out, &engines)
            }
            GET_WEB_URL => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let url = lock(&self.core).web_url().to_string();
                output(out, &url)
            }
            GET_CLOCK => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let clock = clock(&*lock(&self.core));
                output(out, &clock)
            }
            GET_ALERTS => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let alerts = alerts(&*lock(&self.core));
                output(out, &alerts)
            }
            GET_HEALTH => {
                <() as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let health = health(&*lock(&self.core));
                output(out, &health)
            }
            GET_CLOCK_HISTORY => {
                let (count,) = <(u16,) as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let points = clock_history(&*lock(&self.core), count);
                output(out, &points)
            }
            GET_EVENTS => {
                let (count,) = <(u16,) as Params>::decode_params(param_count, params)
                    .map_err(|_| OcaStatus::ParameterError)?;
                let events = events(&*lock(&self.core), count);
                output(out, &events)
            }
            SET_LABEL => Err(OcaStatus::NotImplemented),
            _ if method.level == 3 => Err(OcaStatus::BadMethod),
            _ => dispatch_oca_agent(self, cx, method, param_count, params, out),
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}
