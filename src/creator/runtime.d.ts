import type { Layer, Pose, Project } from './model';

export type Bands = Record<Layer['band'], number>;
export interface Frame {
  pointer?: { x: number; y: number };
  audio?: Bands;
  /** Omit to paint the current video frame without playing or seeking. */
  playing?: boolean;
  cover?: boolean;
  output?: HTMLCanvasElement;
  preserveMedia?: boolean;
}
export interface Painter {
  draw(project: Project, ms: number, state?: Frame): void;
  dispose(): void;
}
export function createFrameClock(): (
  now: number,
  fps: number,
  immediate?: boolean,
  playTime?: number,
) => number | null;
export function loopTime(ms: number, duration: number): number;
export function fontPixels(size: number): number;
export function poseAt(layer: Layer, ms: number): Pose;
export function hitLayer(layers: Layer[], time: number, x: number, y: number): string | null;
export function animated(project: Project): boolean;
export function spectrum(bins: number[]): Bands;
export function withProperties(project: Project, props: Record<string, unknown>): Project;
export function createPainter(
  canvas: HTMLCanvasElement,
  options?: {
    resolve?: (asset: string) => string;
    redraw?: () => void;
    problem?: (asset: string) => void;
    decoded?: (asset: string, el: HTMLImageElement | HTMLVideoElement) => void;
    crossOrigin?: boolean;
  },
): Painter;
export function installPlayer(canvas: HTMLCanvasElement, original: Project): void;
