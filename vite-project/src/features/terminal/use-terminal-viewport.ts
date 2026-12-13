import { useLayoutEffect, useRef, useState } from 'react';

export function useTerminalViewport() {
    const host = useRef<HTMLDivElement>(null);
    const [viewport, setViewport] = useState({ top: 0, bottom: 0, left: 0, right: 0, compact: false });

    useLayoutEffect(() => {
        const element = host.current!;
        const visual = window.visualViewport;
        const measure = () => {
            const bounds = element.getBoundingClientRect();
            const top = visual?.offsetTop ?? 0;
            const left = visual?.offsetLeft ?? 0;
            const insetLeft = Math.max(0, left - bounds.left);
            const insetRight = Math.max(0, bounds.right - left - (visual?.width ?? window.innerWidth));
            setViewport({
                left: insetLeft,
                right: insetRight,
                top: Math.max(0, top - bounds.top),
                bottom: Math.max(0, bounds.bottom - top - (visual?.height ?? window.innerHeight)),
                compact: bounds.width - insetLeft - insetRight < 760,
            });
        };
        measure();
        const observer = new ResizeObserver(measure);
        observer.observe(element);
        visual?.addEventListener('resize', measure);
        visual?.addEventListener('scroll', measure);
        return () => {
            observer.disconnect();
            visual?.removeEventListener('resize', measure);
            visual?.removeEventListener('scroll', measure);
        };
    }, []);

    return { host, ...viewport };
}
