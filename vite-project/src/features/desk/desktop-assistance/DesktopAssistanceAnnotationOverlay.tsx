import { useCallback, useEffect, useLayoutEffect, useRef, useState, type PointerEvent } from 'react';
import { computeVideoContentRectInOverlay, type VideoContentRect } from '../video-content-rect';
import {
    clampAnnotationLabelOffset,
    focusRegionFromOverlayDrag,
    mapAnnotationToRect,
    type DesktopAssistanceAnnotation,
    type DesktopAssistanceFocusRegion,
} from './annotation-state';

type Props = {
    videoRef: React.RefObject<HTMLVideoElement | null>;
    annotations: DesktopAssistanceAnnotation[];
    /** Re-measure whenever CSS transform (zoom/pan) changes on `<video>`. */
    videoTransform: string;
    /** Highlighted step order for step-linking pulse animation. */
    activeOrder?: number | null;
    /** Optional active circle-to-ask focus region drawn by the owner. */
    focusRegion?: DesktopAssistanceFocusRegion | null;
    /** When true, captures pointer drags to draw a normalized `user_focus_region`. */
    circleToAskActive?: boolean;
    onFocusRegionSelected?: (region: DesktopAssistanceFocusRegion) => void;
    onAnnotationClick?: (order: number) => void;
};

/**
 * 1× vector overlay rendering desktop-assistance annotations anchored to the
 * remote `<video>` content rectangle with viewport edge clamping, pulse
 * highlighting, step linking, and optional reverse circle-to-ask selection.
 */
export function DesktopAssistanceAnnotationOverlay({
    videoRef,
    annotations,
    videoTransform,
    activeOrder = null,
    focusRegion = null,
    circleToAskActive = false,
    onFocusRegionSelected,
    onAnnotationClick,
}: Props) {
    const overlayRef = useRef<HTMLDivElement | null>(null);
    const [contentRect, setContentRect] = useState<VideoContentRect | null>(null);
    const dragStartRef = useRef<{ x: number; y: number } | null>(null);
    const [dragPreview, setDragPreview] = useState<DesktopAssistanceFocusRegion | null>(null);

    const measure = useCallback(() => {
        const overlay = overlayRef.current;
        const video = videoRef.current;
        if (!overlay || !video) {
            setContentRect(null);
            return;
        }
        const next = computeVideoContentRectInOverlay(
            overlay.getBoundingClientRect(),
            video.getBoundingClientRect(),
            video.videoWidth,
            video.videoHeight,
        );
        setContentRect(prev => {
            if (!next && !prev) return prev;
            if (
                next &&
                prev &&
                prev.offsetX === next.offsetX &&
                prev.offsetY === next.offsetY &&
                prev.width === next.width &&
                prev.height === next.height
            ) {
                return prev;
            }
            return next;
        });
    }, [videoRef]);

    const visible = annotations.length > 0 || focusRegion !== null || circleToAskActive;

    useEffect(() => {
        if (!visible) {
            setContentRect(null);
            return;
        }
        measure();
        const overlay = overlayRef.current;
        const video = videoRef.current;
        if (!overlay || !video) return;

        const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(measure) : null;
        ro?.observe(overlay);
        ro?.observe(video);
        video.addEventListener('loadedmetadata', measure);
        video.addEventListener('resize', measure);
        window.addEventListener('resize', measure);

        return () => {
            ro?.disconnect();
            video.removeEventListener('loadedmetadata', measure);
            video.removeEventListener('resize', measure);
            window.removeEventListener('resize', measure);
        };
    }, [visible, measure, videoRef]);

    useLayoutEffect(() => {
        if (visible) {
            measure();
        }
    }, [visible, measure, videoTransform]);

    const toLocalPoint = (event: PointerEvent<HTMLDivElement>) => {
        const rect = overlayRef.current?.getBoundingClientRect();
        if (!rect) return null;
        return { x: event.clientX - rect.left, y: event.clientY - rect.top };
    };

    const handlePointerDown = (event: PointerEvent<HTMLDivElement>) => {
        if (!circleToAskActive || !contentRect) return;
        event.preventDefault();
        event.stopPropagation();
        const pt = toLocalPoint(event);
        if (!pt) return;
        dragStartRef.current = pt;
        setDragPreview(null);
        event.currentTarget.setPointerCapture(event.pointerId);
    };

    const handlePointerMove = (event: PointerEvent<HTMLDivElement>) => {
        if (!circleToAskActive || !dragStartRef.current || !contentRect) return;
        event.preventDefault();
        event.stopPropagation();
        const pt = toLocalPoint(event);
        if (!pt) return;
        setDragPreview(focusRegionFromOverlayDrag(dragStartRef.current, pt, contentRect));
    };

    const handlePointerUp = (event: PointerEvent<HTMLDivElement>) => {
        if (!circleToAskActive || !dragStartRef.current || !contentRect) return;
        event.preventDefault();
        event.stopPropagation();
        const pt = toLocalPoint(event);
        const region = pt ? focusRegionFromOverlayDrag(dragStartRef.current, pt, contentRect) : null;
        dragStartRef.current = null;
        setDragPreview(null);
        if (region) {
            onFocusRegionSelected?.(region);
        }
    };

    if (!visible) {
        return null;
    }

    const displayedRegion = dragPreview ?? focusRegion;

    return (
        <div
            ref={overlayRef}
            className={`absolute inset-0 z-20 overflow-hidden ${
                circleToAskActive ? 'pointer-events-auto cursor-crosshair' : 'pointer-events-none'
            }`}
            aria-hidden={!circleToAskActive}
            data-testid="desktop-assist-annotation-overlay"
            onPointerDown={handlePointerDown}
            onPointerMove={handlePointerMove}
            onPointerUp={handlePointerUp}
            onPointerCancel={() => {
                dragStartRef.current = null;
                setDragPreview(null);
            }}
        >
            {contentRect && displayedRegion && (
                <div
                    data-testid="desktop-assist-focus-region"
                    className="pointer-events-none absolute rounded-md border-2 border-dashed border-sky-400 bg-sky-400/15 shadow-[0_0_0_1px_rgba(0,0,0,0.45)]"
                    style={{
                        left: contentRect.offsetX + (displayedRegion.x / 1000) * contentRect.width,
                        top: contentRect.offsetY + (displayedRegion.y / 1000) * contentRect.height,
                        width: Math.max(8, (displayedRegion.width / 1000) * contentRect.width),
                        height: Math.max(8, (displayedRegion.height / 1000) * contentRect.height),
                    }}
                />
            )}
            {contentRect &&
                annotations.map(ann => {
                    const mapped = mapAnnotationToRect(ann, contentRect);
                    const isPulsed = activeOrder === ann.order;
                    const clampedLabel = clampAnnotationLabelOffset(mapped, contentRect);
                    if (ann.kind === 'point') {
                        return (
                            <div key={ann.id}>
                                <button
                                    type="button"
                                    disabled={!onAnnotationClick}
                                    onClick={(e) => {
                                        e.stopPropagation();
                                        onAnnotationClick?.(ann.order);
                                    }}
                                    className={`absolute flex h-7 w-7 -translate-x-1/2 -translate-y-1/2 items-center justify-center rounded-full border-2 border-amber-400 bg-amber-400/20 shadow-[0_0_0_2px_rgba(0,0,0,0.55)] ${
                                        isPulsed ? 'animate-pulse ring-4 ring-amber-300/70' : ''
                                    } ${onAnnotationClick && !circleToAskActive ? 'pointer-events-auto cursor-pointer' : 'pointer-events-none'}`}
                                    style={{ left: mapped.x, top: mapped.y }}
                                >
                                    <span className="text-[11px] font-bold text-amber-100 drop-shadow">
                                        {ann.order}
                                    </span>
                                </button>
                                <div
                                    className="pointer-events-none absolute max-w-[200px] truncate rounded bg-black/80 px-1.5 py-0.5 text-[11px] font-medium text-amber-100 shadow"
                                    style={{
                                        left: clampedLabel.left,
                                        top: clampedLabel.top,
                                    }}
                                >
                                    {ann.label}
                                </div>
                            </div>
                        );
                    }
                    return (
                        <div key={ann.id}>
                            <div
                                className={`pointer-events-none absolute rounded-md border-2 border-amber-400 bg-amber-400/10 shadow-[0_0_0_1px_rgba(0,0,0,0.45)] ${
                                    isPulsed ? 'animate-pulse ring-4 ring-amber-300/70' : ''
                                }`}
                                style={{
                                    left: mapped.x,
                                    top: mapped.y,
                                    width: Math.max(8, mapped.width),
                                    height: Math.max(8, mapped.height),
                                }}
                            />
                            <button
                                type="button"
                                disabled={!onAnnotationClick}
                                onClick={(e) => {
                                    e.stopPropagation();
                                    onAnnotationClick?.(ann.order);
                                }}
                                className={`absolute flex max-w-[220px] items-center gap-1 rounded bg-black/85 px-1.5 py-0.5 text-[11px] font-medium text-amber-100 shadow ${
                                    onAnnotationClick && !circleToAskActive ? 'pointer-events-auto cursor-pointer' : 'pointer-events-none'
                                }`}
                                style={{
                                    left: clampedLabel.left,
                                    top: clampedLabel.top,
                                }}
                            >
                                <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-full bg-amber-400 text-[10px] font-bold text-black">
                                    {ann.order}
                                </span>
                                <span className="truncate">{ann.label}</span>
                            </button>
                        </div>
                    );
                })}
        </div>
    );
}
