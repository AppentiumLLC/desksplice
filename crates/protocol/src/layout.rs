use crate::messages::{DeviceId, ScreenEdge};
use std::collections::HashMap;

#[derive(Debug, Default, Clone)]
pub struct LayoutMap {
    links: HashMap<(DeviceId, ScreenEdge), DeviceId>,
}

impl LayoutMap {
    pub fn link(&mut self, from: DeviceId, edge: ScreenEdge, to: DeviceId) {
        self.links.insert((from, edge), to);
        self.links.insert((to, edge.opposite()), from);
    }

    pub fn neighbor(&self, device: DeviceId, edge: ScreenEdge) -> Option<DeviceId> {
        self.links.get(&(device, edge)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_peers_bidirectionally() {
        let mac = DeviceId::random();
        let win = DeviceId::random();
        let mut layout = LayoutMap::default();
        layout.link(mac, ScreenEdge::Right, win);

        assert_eq!(layout.neighbor(mac, ScreenEdge::Right), Some(win));
        assert_eq!(layout.neighbor(win, ScreenEdge::Left), Some(mac));
        assert_eq!(layout.neighbor(mac, ScreenEdge::Left), None);
    }
}
