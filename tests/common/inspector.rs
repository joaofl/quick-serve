//! A client of egui's inspection protocol: sees a running window's widgets
//! (its accessibility tree) and uses them, as a person would. Needs the app
//! built with `--features inspection` and run with `EGUI_INSPECTION=host:port`.

#![allow(dead_code)] // Each test crate uses part of it

use std::net::TcpStream;
use std::time::{Duration, Instant};

use egui::accesskit::{Action, ActionData, ActionRequest, Node, NodeId, Role, Toggled, TreeId};
use egui_inspection::protocol::{read_handshake, read_message, write_message, Request, Response};

pub struct Inspector {
    pub stream: TcpStream,
}

impl Inspector {
    /// Connects to the window, waiting for it to open; `alive` panics if the
    /// app exited meanwhile
    pub fn connect(port: u16, timeout: Duration, alive: &mut dyn FnMut()) -> Inspector {
        let deadline = Instant::now() + timeout;
        loop {
            alive();
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                stream.set_read_timeout(Some(timeout)).unwrap();
                read_handshake(&mut stream).expect("not an egui inspection peer");
                return Inspector { stream };
            }
            assert!(Instant::now() < deadline, "the window did not open within {:?}", timeout);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn request(&mut self, request: Request) -> Response {
        write_message(&mut self.stream, &request).expect("cannot send to the window");
        match read_message(&mut self.stream).expect("no answer from the window") {
            Response::Error { message } => panic!("the window refused {:?}: {}", request, message),
            response => response,
        }
    }

    pub fn nodes(&mut self) -> Vec<(NodeId, Node)> {
        match self.request(Request::GetTree) {
            Response::Tree { accesskit: Some(tree), .. } => tree.nodes,
            Response::Tree { accesskit: None, .. } => vec![],
            other => panic!("unexpected answer: {:?}", other),
        }
    }

    /// Everything the window shows, to tell what went wrong
    pub fn shown(&mut self) -> Vec<String> {
        self.nodes().iter().filter_map(|(_, n)| text_of(n).map(String::from)).collect()
    }

    /// The first widget whose label (or text, for labels) contains `text`
    pub fn find(&mut self, text: &str) -> Option<(NodeId, Node)> {
        self.nodes().into_iter().find(|(_, n)| text_of(n).is_some_and(|t| t.contains(text)))
    }

    /// The widget named exactly `name`: by its own label, or by the label it
    /// is labelled by (e.g. the field next to "Folder")
    pub fn named(&mut self, name: &str) -> Option<(NodeId, Node)> {
        let nodes = self.nodes();
        let labels: Vec<NodeId> = nodes.iter().filter(|(_, n)| text_of(n) == Some(name)).map(|(id, _)| *id).collect();
        let labelled = |n: &Node| n.labelled_by().iter().any(|l| labels.contains(l));
        let mut found = nodes.into_iter().filter(|(_, n)| n.role() != Role::Label && (n.label() == Some(name) || labelled(n)));
        found.next()
    }

    /// Waits until `check` finds what it looks for
    pub fn wait<T>(&mut self, what: &str, timeout: Duration, alive: &mut dyn FnMut(), mut check: impl FnMut(&mut Inspector) -> Option<T>) -> T {
        let deadline = Instant::now() + timeout;
        loop {
            alive();
            if let Some(found) = check(self) {
                return found;
            }
            if Instant::now() >= deadline {
                let shown = self.shown();
                panic!("{} was not shown within {:?}. Shown: {:?}", what, timeout, shown);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn apply(&mut self, events: Vec<egui::Event>) {
        assert!(matches!(self.request(Request::ApplyEvents { events }), Response::Done));
    }

    pub fn act(&mut self, node: NodeId, action: Action, data: Option<ActionData>) {
        self.apply(vec![egui::Event::AccessKitActionRequest(ActionRequest { action, target_tree: TreeId::ROOT, target_node: node, data })]);
    }

    pub fn click(&mut self, node: NodeId) {
        self.act(node, Action::Click, None);
    }

    pub fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        self.apply(vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]);
    }
}

/// What a widget says: its label, or the text of a label
pub fn text_of(node: &Node) -> Option<&str> {
    node.label().or_else(|| node.value())
}

pub fn is_on(node: &Node) -> bool {
    node.toggled() == Some(Toggled::True)
}
