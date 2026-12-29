import { useCallback, useEffect, useRef, useState } from 'react';
import { computeVideoContentRectInOverlay, type VideoContentRect } from '../video-content-rect';
import { mapAnnotationToRect, type DesktopAssistanceAnnotation } from './annotation-state';

type Props = {
    videoRef: React.RefObject<HTMLVideoElement | null>;
    annotations: DesktopAssistanceAnnotation[];
    /** Re-measure whenever CSS transform (zoom/pan) changes on `<video>`. */
    videoTransform: string;
};

/**
 * Strictly read-only, non-interactive overlay rendering desktop-assistance
 * annotations anchored to the remote `<video>` content rectangle.
 * Reuses `computeVideoContentRectInOverlay` to match `whiteboard-canvas.tsx`.
 */
export function DesktopAssistanceAnnotationOverlay({
    videoRef,
    annotations,
    videoTransform,
}: Props) {
    const overlayRef = useRef<HTMLDivElement | null>(null);
    const [contentRect, setContentRect] = useState<VideoContentRect | null>(null);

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

    useEffect(() => {
        if (annotations.length === 0) {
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
    }, [annotations.length, measure, videoRef, videoTransform]);

    if (annotations.length === 0) {
        return null;
    }

    return (
        <div
            ref={overlayRef}
            className="pointer-events-none absolute inset-0 z-20 overflow-hidden"
            aria-hidden="true"
            data-testid="desktop-assist-annotation-overlay"
        >
            {contentRect &&
                annotations.map(ann => {
                    const mapped = mapAnnotationToRect(ann, contentRect);
                    if (ann.kind === 'point') {
                        return (
                            <div
                                key={ann.id}
                                className="absolute -translate-x-1/2 -translate-y-1/2"
                                style={{ left: mapped.x, top: mapped.y }}
                            >
                                <div className="flex h-7 w-7 items-center justify-center rounded-full border-2 border-amber-400 bg-amber-400/20 shadow-[0_0_0_2px_rgba(0,0,0,0.55)]">
                                    <span className="text-[11px] font-bold text-amber-100 drop-shadow">
                                        {ann.order}
                                    </span>
                                </div>
                                <div className="mt-1 max-w-[200px] truncate rounded bg-black/80 px-1.5 py-0.5 text-[11px] font-medium text-amber-100 shadow">
                                    {ann.label}
                                </div>
                            </div>
                        );
                    }
                    const badgeAbove = mapped.y >= 24;
                    return (
                        <div
                            key={ann.id}
                            className="absolute rounded-md border-2 border-amber-400 bg-amber-400/10 shadow-[0_0_0_1px_rgba(0,0,0,0.45)]"
                            style={{
                                left: mapped.x,
                                top: mapped.y,
                                width: Math.max(8, mapped.width),
                                height: Math.max(8, mapped.height),
                            }}
                        >
                            <div
                                className={`absolute left-0 flex max-w-[240px] items-center gap-1 rounded bg-black/85 px-1.5 py-0.5 text-[11px] font-medium text-amber-100 shadow ${
                                    badgeAbove ? '-top-6' : 'top-0.5'
                                }`}
                            >
                                <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-full bg-amber-400 text-[10px] font-bold text-black">
                                    {ann.order}
                                </span>
                                <span className="truncate">{ann.label}</span>
                            </div>
                        </div>
                    );
                })}
        </div>
    );
}
