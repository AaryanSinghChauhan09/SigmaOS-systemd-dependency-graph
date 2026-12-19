// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use systemd_dependency_graph::parse_unit_deps;

#[test]
fn parse_unit_deps_extracts_requires_and_wants() {
    // Arrange
    let unit = "[Unit]\nRequires=network.target\nWants=dbus.service\n";

    // Act
    let edges = parse_unit_deps("sigma.service", unit);

    // Assert
    assert!(edges.len() >= 2);
}
