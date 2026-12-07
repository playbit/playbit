import UIKit

// A status-bar tap on iPhone requires a single onscreen scroll view to opt in.
final class GuestPageScrollView: UIScrollView, UIScrollViewDelegate {
    private weak var target: UIScrollView?

    override init(frame: CGRect) {
        super.init(frame: frame)
        delegate = self
    }
    required init?(coder: NSCoder) { fatalError() }

    func updateScrollTarget(in guest: UIView?) {
        if let guest, let target, target === self || target.isDescendant(of: guest) { return }
        select(GuestStackView.firstViewport(in: guest))
    }
    func scrollViewWillBeginDragging(_ scrollView: UIScrollView) { select(self) }
    func guestWillBeginDragging(_ viewport: GuestScrollView) {
        let insets = viewport.adjustedContentInset
        if viewport.contentSize.height + insets.top + insets.bottom > viewport.bounds.height {
            select(viewport)
        }
    }
    private func select(_ next: UIScrollView?) {
        target?.scrollsToTop = false
        target = next
        // Keep an explicit page drag across scene updates. With no guest
        // viewport yet, the page is the default and can yield to the first one.
        scrollsToTop = next == nil || next === self
        next?.scrollsToTop = true
    }
}

// Keep the native offset while the guest replaces or updates the content.
final class GuestScrollView: UIScrollView, UIScrollViewDelegate {
    var onDrag: ((GuestScrollView) -> Void)?
    private weak var content: UIView?
    private var contrastTracks: (vertical: UIView, horizontal: UIView)?
    private var hideTracks: Timer?

    override init(frame: CGRect) {
        super.init(frame: frame)
        scrollsToTop = false
        delegate = self
        delaysContentTouches = false
        // Prefer the child's height within the space left by the host stack.
        let fitHeight = heightAnchor.constraint(equalTo: contentLayoutGuide.heightAnchor)
        fitHeight.priority = .fittingSizeLevel
        // If the fixed controls fill the screen, keep one row reachable by
        // scrolling the host page.
        let oneRow = heightAnchor.constraint(greaterThanOrEqualToConstant: 44)
        oneRow.priority = UILayoutPriority(249)
        NSLayoutConstraint.activate([fitHeight, oneRow])
    }
    required init?(coder: NSCoder) { fatalError() }
    override func touchesShouldCancel(in view: UIView) -> Bool {
        view is UIButton || super.touchesShouldCancel(in: view)
    }
    func setComplexBackground(_ complex: Bool) {
        guard complex != (contrastTracks != nil) else { return }
        if complex {
            // Keep native white indicators legible over light and dark artwork.
            // The backing sits between guest content and UIKit's indicators.
            let vertical = UIView(), horizontal = UIView()
            for track in [vertical, horizontal] {
                track.isUserInteractionEnabled = false
                track.alpha = 0
                track.backgroundColor = .black.withAlphaComponent(0.8)
                insertSubview(track, at: 0)
            }
            if let content { sendSubviewToBack(content) }
            contrastTracks = (vertical, horizontal)
            indicatorStyle = .white
        } else {
            hideTracks?.invalidate()
            hideTracks = nil
            contrastTracks?.vertical.removeFromSuperview()
            contrastTracks?.horizontal.removeFromSuperview()
            contrastTracks = nil
            indicatorStyle = .default
        }
        setNeedsLayout()
    }
    // Offset changes also cover accessibility and programmatic scrolling.
    // During a drag UIKit owns the end signal; other motion renews one timeout.
    private func showTracks(fadeAfterDelay: Bool) {
        guard let tracks = contrastTracks else { return }
        if tracks.vertical.alpha == 0 {
            for track in [tracks.vertical, tracks.horizontal] {
                track.layer.removeAllAnimations()
                track.alpha = 1
            }
        }
        if !fadeAfterDelay {
            hideTracks?.invalidate()
            hideTracks = nil
            return
        }
        if let hideTracks {
            hideTracks.fireDate = Date(timeIntervalSinceNow: 0.3)
        } else {
            let timer = Timer(timeInterval: 0.3, repeats: false) { [weak self] _ in
                guard let self, let tracks = self.contrastTracks else { return }
                self.hideTracks = nil
                UIView.animate(withDuration: 0.25) {
                    tracks.vertical.alpha = 0
                    tracks.horizontal.alpha = 0
                }
            }
            hideTracks = timer
            RunLoop.main.add(timer, forMode: .common)
        }
    }
    override func flashScrollIndicators() {
        super.flashScrollIndicators()
        showTracks(fadeAfterDelay: !isDragging && !isDecelerating)
    }
    func scrollViewWillBeginDragging(_ scrollView: UIScrollView) { onDrag?(self) }
    func scrollViewDidScroll(_ scrollView: UIScrollView) {
        showTracks(fadeAfterDelay: !isDragging && !isDecelerating)
    }
    func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
        if !decelerate { showTracks(fadeAfterDelay: true) }
    }
    func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) { showTracks(fadeAfterDelay: true) }
    override func layoutSubviews() {
        super.layoutSubviews()
        guard let tracks = contrastTracks else { return }
        let edge: CGRectEdge = effectiveUserInterfaceLayoutDirection == .rightToLeft ? .minXEdge : .maxXEdge
        tracks.vertical.frame = bounds.divided(atDistance: 8, from: edge).slice
        tracks.horizontal.frame = bounds.divided(atDistance: 8, from: .maxYEdge).slice
        tracks.vertical.isHidden = contentSize.height <= bounds.height
        tracks.horizontal.isHidden = contentSize.width <= bounds.width
    }
    func display(_ child: UIView) {
        guard child !== content else { return }
        content?.removeFromSuperview()
        content = child
        child.translatesAutoresizingMaskIntoConstraints = false
        insertSubview(child, at: 0)
        let fitWidth = child.widthAnchor.constraint(equalTo: frameLayoutGuide.widthAnchor)
        fitWidth.priority = .defaultHigh
        NSLayoutConstraint.activate([
            child.leadingAnchor.constraint(equalTo: contentLayoutGuide.leadingAnchor),
            child.trailingAnchor.constraint(equalTo: contentLayoutGuide.trailingAnchor),
            child.topAnchor.constraint(equalTo: contentLayoutGuide.topAnchor),
            child.bottomAnchor.constraint(equalTo: contentLayoutGuide.bottomAnchor),
            fitWidth
        ])
    }
}

// Scroll branches share the remaining space along a stack's axis. In a row
// only those branches stretch vertically; ordinary controls stay centered.
final class GuestStackView: UIStackView {
    private var firstViewport: GuestScrollView?
    private var sizedViews: [UIView] = []
    private var sizingConstraints: [NSLayoutConstraint] = []

    static func firstViewport(in view: UIView?) -> GuestScrollView? {
        view as? GuestScrollView ?? (view as? GuestStackView)?.firstViewport
    }

    func layoutScrollBranches(along direction: NSLayoutConstraint.Axis) {
        var views: [UIView] = []
        firstViewport = nil
        for branch in arrangedSubviews {
            guard let viewport = Self.firstViewport(in: branch) else { continue }
            if firstViewport == nil { firstViewport = viewport }
            // In a column, share the viewports' heights after accounting for
            // fixed controls inside each branch.
            views.append(direction == .horizontal ? branch : viewport)
        }
        let crossAxis: Alignment = direction == .horizontal ? .center : .fill
        guard axis != direction || alignment != crossAxis || views != sizedViews else { return }
        NSLayoutConstraint.deactivate(sizingConstraints)
        sizingConstraints.removeAll(keepingCapacity: true)
        axis = direction
        alignment = crossAxis
        sizedViews = views
        guard let first = views.first else { return }
        for view in views {
            if direction == .horizontal {
                // Let the scroll branches absorb spare width even when their
                // rows have shorter titles than the surrounding fixed controls.
                let fill = view.widthAnchor.constraint(equalTo: widthAnchor)
                fill.priority = UILayoutPriority(251)
                sizingConstraints.append(fill)
                sizingConstraints.append(view.heightAnchor.constraint(equalTo: heightAnchor))
            }
            if view !== first {
                let dimension = direction == .horizontal ? view.widthAnchor : view.heightAnchor
                let firstDimension = direction == .horizontal ? first.widthAnchor : first.heightAnchor
                let equalShare = dimension.constraint(equalTo: firstDimension)
                // A column must fit the host (248) before equalizing heights.
                equalShare.priority = UILayoutPriority(direction == .horizontal ? 999 : 247)
                sizingConstraints.append(equalShare)
            }
        }
        NSLayoutConstraint.activate(sizingConstraints)
    }
}
