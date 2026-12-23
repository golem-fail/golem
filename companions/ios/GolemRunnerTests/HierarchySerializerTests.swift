import Foundation
import Testing
import XCTest

/// Unit tests for `HierarchySerializer`'s pure serialization logic, driven by
/// `MockSnapshot` so no running app or simulator UI automation is needed.
struct HierarchySerializerTests {
    @Test func elementTypeNameMapsKnownTypes() {
        #expect(HierarchySerializer.elementTypeName(.button) == "button")
        #expect(HierarchySerializer.elementTypeName(.staticText) == "text")
        #expect(HierarchySerializer.elementTypeName(.checkBox) == "checkbox")
        #expect(HierarchySerializer.elementTypeName(.secureTextField) == "secure_text_field")
        #expect(HierarchySerializer.elementTypeName(.any) == "any")
    }

    @Test func serializeNodeEmitsCoreFields() {
        let snap = MockSnapshot(
            elementType: .button,
            identifier: "submit",
            label: "Increment",
            title: "+",
            frame: CGRect(x: 10, y: 20, width: 30, height: 40)
        )
        let node = HierarchySerializer.serializeNodePublic(snap)
        #expect(node["element_type"] as? String == "button")
        #expect(node["id"] as? String == "submit")
        #expect(node["label"] as? String == "Increment")
        #expect(node["title"] as? String == "+")
        // `text` prefers a non-empty title over the label.
        #expect(node["text"] as? String == "+")
        #expect(node["enabled"] as? Bool == true)
        let bounds = node["bounds"] as? [String: Int]
        #expect(bounds == ["x": 10, "y": 20, "width": 30, "height": 40])
        // Mock has no `visibleFrame` → serializer falls back to `frame`.
        #expect((node["visible_bounds"] as? [String: Int]) == bounds)
    }

    @Test func serializeNodeFallsBackToLabelForText() {
        let snap = MockSnapshot(elementType: .staticText, label: "Hello", title: "")
        let node = HierarchySerializer.serializeNodePublic(snap)
        #expect(node["text"] as? String == "Hello")
    }

    @Test func serializeNodeRecursesChildren() {
        let child = MockSnapshot(elementType: .staticText, label: "child")
        let parent = MockSnapshot(elementType: .group, label: "parent", children: [child])
        let node = HierarchySerializer.serializeNodePublic(parent)
        let kids = node["children"] as? [[String: Any]]
        #expect(kids?.count == 1)
        #expect(kids?.first?["label"] as? String == "child")
    }

    @Test func serializeNodeOmitsEmptyChildren() {
        let node = HierarchySerializer.serializeNodePublic(MockSnapshot(elementType: .other))
        #expect(node["children"] == nil)
    }

    private func visible(_ node: [String: Any]?) -> [String: Int]? {
        node?["visible_bounds"] as? [String: Int]
    }

    @Test func visibleBoundsAreClippedByEveryAncestor() throws {
        let label = MockSnapshot(
            elementType: .staticText, frame: CGRect(x: 0, y: 90, width: 300, height: 40))
        // Larger than the list it sits in, so the list still does the clipping.
        let row = MockSnapshot(frame: CGRect(x: 0, y: 80, width: 300, height: 60), children: [label])
        let list = MockVisibleSnapshot(
            frame: CGRect(x: 10, y: 0, width: 200, height: 100), children: [row])
        let node = HierarchySerializer.serializeNodePublic(list)

        let rowNode = try #require((node["children"] as? [[String: Any]])?.first)
        #expect(visible(rowNode) == ["x": 10, "y": 80, "width": 200, "height": 20])
        let labelNode = try #require((rowNode["children"] as? [[String: Any]])?.first)
        #expect(visible(labelNode) == ["x": 10, "y": 90, "width": 200, "height": 10])
        #expect((labelNode["bounds"] as? [String: Int]) == ["x": 0, "y": 90, "width": 300, "height": 40])
    }

    // The host clips to the screen itself, and takes a node with nothing to
    // show at its own frame.
    @Test func aNodeOutsideItsParentKeepsItsFrameAsVisibleBounds() {
        let below = MockSnapshot(frame: CGRect(x: 0, y: 500, width: 100, height: 40))
        let list = MockVisibleSnapshot(
            frame: CGRect(x: 0, y: 0, width: 200, height: 100), children: [below])
        let node = HierarchySerializer.serializeNodePublic(list)
        let child = (node["children"] as? [[String: Any]])?.first
        #expect(visible(child) == ["x": 0, "y": 500, "width": 100, "height": 40])
    }

    private func screen(_ children: [XCUIElementSnapshot]) -> MockSnapshot {
        let window = MockSnapshot(
            elementType: .window, frame: CGRect(x: 0, y: 0, width: 400, height: 800),
            children: children)
        return MockSnapshot(
            elementType: .application, frame: CGRect(x: 0, y: 0, width: 400, height: 800),
            children: [window])
    }

    private func bar(_ y: CGFloat) -> MockSnapshot {
        MockSnapshot(elementType: .toolbar, frame: CGRect(x: 0, y: y, width: 400, height: 44))
    }

    private var keyboard: MockSnapshot {
        MockSnapshot(elementType: .keyboard, frame: CGRect(x: 0, y: 500, width: 400, height: 300))
    }

    @Test func keyboardHeightIsZeroWithoutAKeyboard() {
        #expect(HierarchySerializer.keyboardHeight(screen([bar(756)])) == 0)
    }

    @Test func keyboardHeightReachesTheBottomOfTheScreen() {
        #expect(HierarchySerializer.keyboardHeight(screen([keyboard])) == 300)
    }

    @Test func keyboardHeightCountsTheBarAboveTheKeysOnly() {
        #expect(HierarchySerializer.keyboardHeight(screen([keyboard, bar(456)])) == 344)
        #expect(HierarchySerializer.keyboardHeight(screen([keyboard, bar(60)])) == 300)
    }
}
