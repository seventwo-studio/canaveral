//! Contract-owned scenarios for adapters implementing stream bindings.

use crate::{
    DisplayFrame, DisplayFrames, Manifest, NetworkForward, NetworkTunnel, Operation, Request,
};

const TICKET_CREDIT: u32 = 1024;
const TICKETS_PER_STREAM: u64 = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Binding,
    Flow,
    Limit,
}

pub enum Binding {
    Tunnel {
        request: u64,
        port: u16,
    },
    Forward {
        request: u64,
        port: u16,
    },
    Display {
        request: u64,
        view: u64,
        cursor: u64,
    },
    Connection {
        control: u64,
        event: u64,
    },
    Frame {
        control: u64,
        event: u64,
    },
}

pub enum Ticket {
    Connection,
    Frame(DisplayFrame),
}

pub enum Step {
    Request(u64, Request),
    Approve(u64),
    Cancel(u64),
    Open(u64, Binding),
    Ready(u64),
    Grant(u64, u32),
    Issue(u64, u64, Ticket),
    Reject(u64, u64),
    NodeData(u64),
}

pub trait Harness {
    fn apply(&mut self, step: Step) -> Result<(), Refusal>;
    fn node_active(&self) -> bool;
}

#[derive(Clone, Copy)]
pub enum Case {
    DirectRequestBinding,
    TicketIssue,
    TicketRedeem,
    TicketReject,
    TicketDoubleRedeem,
    StreamTicketWindow,
    ConnectionTicketWindow,
    TicketCreditOverflow,
    TicketKindMismatch,
    DisplayRejectsNodeData,
    CancelledReservationCannotOpen,
    ReservationOrdering,
    SharedStreamCapacity,
}

impl Case {
    /// The harness translates steps to its protocol. All expected outcomes
    /// and resource limits belong to this suite.
    pub fn check(self, mut h: impl Harness) {
        use Binding::*;
        use Step::*;
        match self {
            Self::DirectRequestBinding => {
                let binding = || Tunnel {
                    request: 1,
                    port: 443,
                };
                assert_eq!(h.apply(Open(1, binding())), Err(Refusal::Binding));
                request_tunnel(&mut h, 1);
                assert_eq!(h.apply(Open(1, binding())), Err(Refusal::Binding));
                h.apply(Approve(1)).unwrap();
                assert_eq!(
                    h.apply(Open(
                        1,
                        Tunnel {
                            request: 2,
                            port: 443
                        }
                    )),
                    Err(Refusal::Binding)
                );
                assert_eq!(
                    h.apply(Open(
                        1,
                        Tunnel {
                            request: 1,
                            port: 444
                        }
                    )),
                    Err(Refusal::Binding)
                );
                h.apply(Open(1, binding())).unwrap();
                h.apply(Ready(1)).unwrap();
            }
            Self::TicketIssue => {
                forward(&mut h, 1);
                h.apply(Grant(1, TICKET_CREDIT)).unwrap();
                h.apply(Issue(1, 0, Ticket::Connection)).unwrap();
            }
            Self::TicketRedeem => {
                forward_ticket(&mut h);
                h.apply(Open(
                    2,
                    Connection {
                        control: 1,
                        event: 0,
                    },
                ))
                .unwrap();
                h.apply(Ready(2)).unwrap();
            }
            Self::TicketReject => {
                forward(&mut h, 1);
                h.apply(Grant(1, TICKET_CREDIT * TICKETS_PER_STREAM as u32))
                    .unwrap();
                h.apply(Issue(1, 0, Ticket::Connection)).unwrap();
                h.apply(Reject(1, 0)).unwrap();
                assert_eq!(
                    h.apply(Open(
                        2,
                        Connection {
                            control: 1,
                            event: 0
                        }
                    )),
                    Err(Refusal::Binding)
                );
                // Reject releases the ticket's charge so its credit can be regranted.
                h.apply(Grant(1, TICKET_CREDIT)).unwrap();
                h.apply(Issue(1, 1, Ticket::Connection)).unwrap();
            }
            Self::TicketDoubleRedeem => {
                forward_ticket(&mut h);
                h.apply(Open(
                    2,
                    Connection {
                        control: 1,
                        event: 0,
                    },
                ))
                .unwrap();
                assert_eq!(
                    h.apply(Open(
                        3,
                        Connection {
                            control: 1,
                            event: 0
                        }
                    )),
                    Err(Refusal::Binding)
                );
            }
            Self::StreamTicketWindow => {
                forward(&mut h, 1);
                fill_window(&mut h, 1);
                assert_eq!(
                    h.apply(Issue(1, TICKETS_PER_STREAM, Ticket::Connection)),
                    Err(Refusal::Flow)
                );
                assert!(
                    !h.node_active(),
                    "uncredited peer notifications must close the channel"
                );
            }
            Self::ConnectionTicketWindow => {
                for id in 1..=8 {
                    forward(&mut h, id);
                    fill_window(&mut h, id);
                }
                forward(&mut h, 9);
                assert_eq!(h.apply(Grant(9, TICKET_CREDIT)), Err(Refusal::Limit));
            }
            Self::TicketCreditOverflow => {
                forward(&mut h, 1);
                h.apply(Grant(1, TICKET_CREDIT * TICKETS_PER_STREAM as u32))
                    .unwrap();
                assert_eq!(h.apply(Grant(1, 1)), Err(Refusal::Flow));
            }
            Self::TicketKindMismatch => {
                forward_ticket(&mut h);
                assert_eq!(
                    h.apply(Open(
                        2,
                        Frame {
                            control: 1,
                            event: 0
                        }
                    )),
                    Err(Refusal::Binding)
                );
                // A failed redemption must leave this ticket available.
                h.apply(Open(
                    2,
                    Connection {
                        control: 1,
                        event: 0,
                    },
                ))
                .unwrap();
            }
            Self::DisplayRejectsNodeData => {
                h.apply(Request(
                    1,
                    crate::Request::new(
                        Operation::DisplayFrames,
                        None,
                        DisplayFrames {
                            view: 7,
                            cursor: 1,
                            control: 1,
                        },
                    )
                    .unwrap(),
                ))
                .unwrap();
                h.apply(Approve(1)).unwrap();
                h.apply(Open(
                    1,
                    Display {
                        request: 1,
                        view: 7,
                        cursor: 1,
                    },
                ))
                .unwrap();
                h.apply(Ready(1)).unwrap();
                h.apply(Grant(1, TICKET_CREDIT)).unwrap();
                h.apply(Issue(
                    1,
                    0,
                    Ticket::Frame(DisplayFrame {
                        sequence: 1,
                        width: 800,
                        height: 600,
                        mime: "image/png".into(),
                        manifest: Manifest::of(b"pixels"),
                    }),
                ))
                .unwrap();
                assert_eq!(
                    h.apply(Open(
                        2,
                        Connection {
                            control: 1,
                            event: 0
                        }
                    )),
                    Err(Refusal::Binding)
                );
                h.apply(Open(
                    2,
                    Frame {
                        control: 1,
                        event: 0,
                    },
                ))
                .unwrap();
                h.apply(Ready(2)).unwrap();
                assert_eq!(h.apply(NodeData(2)), Err(Refusal::Flow));
            }
            Self::CancelledReservationCannotOpen => {
                for (id, replied) in [(1, true), (2, false)] {
                    request_tunnel(&mut h, id);
                    if replied {
                        h.apply(Approve(id)).unwrap();
                    }
                    h.apply(Cancel(id)).unwrap();
                    if !replied {
                        h.apply(Approve(id)).unwrap();
                    }
                    assert_eq!(
                        h.apply(Open(
                            id,
                            Tunnel {
                                request: id,
                                port: 443
                            }
                        )),
                        Err(Refusal::Binding)
                    );
                }
                request_tunnel(&mut h, 3);
                h.apply(Approve(3)).unwrap();
                h.apply(Open(
                    3,
                    Tunnel {
                        request: 3,
                        port: 443,
                    },
                ))
                .unwrap();
            }
            Self::ReservationOrdering => {
                // Reserve IDs on both sides of a spare lower ID. A pending
                // reservation blocks a higher open even after the higher
                // request itself has been approved.
                for (request, stream) in [(1, 4), (2, 5), (3, 2)] {
                    h.apply(Request(
                        request,
                        crate::Request::new(
                            Operation::NetworkTunnel,
                            None,
                            NetworkTunnel { port: 443, stream },
                        )
                        .unwrap(),
                    ))
                    .unwrap();
                }
                h.apply(Approve(2)).unwrap();
                h.apply(Approve(3)).unwrap();
                assert_eq!(
                    h.apply(Open(
                        5,
                        Tunnel {
                            request: 2,
                            port: 443
                        }
                    )),
                    Err(Refusal::Binding)
                );
                h.apply(Open(
                    2,
                    Tunnel {
                        request: 3,
                        port: 443,
                    },
                ))
                .unwrap();
                h.apply(Approve(1)).unwrap();
                assert_eq!(
                    h.apply(Open(
                        5,
                        Tunnel {
                            request: 2,
                            port: 443
                        }
                    )),
                    Err(Refusal::Binding)
                );
                h.apply(Cancel(1)).unwrap();
                h.apply(Open(
                    5,
                    Tunnel {
                        request: 2,
                        port: 443,
                    },
                ))
                .unwrap();
            }
            Self::SharedStreamCapacity => {
                forward(&mut h, 1);
                request_tunnel(&mut h, 2);
                h.apply(Approve(2)).unwrap();
                h.apply(Open(
                    2,
                    Tunnel {
                        request: 2,
                        port: 443,
                    },
                ))
                .unwrap();
                h.apply(Ready(2)).unwrap();
                h.apply(Grant(1, 15 * TICKET_CREDIT)).unwrap();
                for id in 3..=17 {
                    let event = id - 3;
                    h.apply(Issue(1, event, Ticket::Connection)).unwrap();
                    let open = h.apply(Open(id, Connection { control: 1, event }));
                    if id <= 16 {
                        open.unwrap();
                        h.apply(Ready(id)).unwrap();
                    } else {
                        assert_eq!(open, Err(Refusal::Limit));
                    }
                }
            }
        }
        if !matches!(self, Self::StreamTicketWindow) {
            assert!(h.node_active(), "local refusals preserve the channel");
        }
    }
}

fn request_tunnel(h: &mut impl Harness, id: u64) {
    h.apply(Step::Request(
        id,
        Request::new(
            Operation::NetworkTunnel,
            None,
            NetworkTunnel {
                port: 443,
                stream: id,
            },
        )
        .unwrap(),
    ))
    .unwrap();
}

fn forward(h: &mut impl Harness, id: u64) {
    h.apply(Step::Request(
        id,
        Request::new(
            Operation::NetworkForward,
            None,
            NetworkForward {
                port: 8443,
                control: id,
            },
        )
        .unwrap(),
    ))
    .unwrap();
    h.apply(Step::Approve(id)).unwrap();
    h.apply(Step::Open(
        id,
        Binding::Forward {
            request: id,
            port: 8443,
        },
    ))
    .unwrap();
    h.apply(Step::Ready(id)).unwrap();
}

fn forward_ticket(h: &mut impl Harness) {
    forward(h, 1);
    h.apply(Step::Grant(1, TICKET_CREDIT)).unwrap();
    h.apply(Step::Issue(1, 0, Ticket::Connection)).unwrap();
}

fn fill_window(h: &mut impl Harness, id: u64) {
    h.apply(Step::Grant(id, TICKET_CREDIT * TICKETS_PER_STREAM as u32))
        .unwrap();
    for event in 0..TICKETS_PER_STREAM {
        h.apply(Step::Issue(id, event, Ticket::Connection)).unwrap();
    }
}
