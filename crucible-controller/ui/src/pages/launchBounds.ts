export interface LaunchBounds {
  maxCost: number;
  maxTime: string;
  /// How long the run may wait for cluster capacity. Blank waits as long as it takes.
  maxQueue?: string;
}

export interface LaunchBoundsWire {
  max_cost: number;
  max_time: string;
  max_queue?: string | null;
}

export const LAUNCH_BOUNDS_FIELDS = ['max_cost', 'max_time', 'max_queue'] as const;

export function launchBoundsWire(bounds: LaunchBounds): LaunchBoundsWire {
  const queue = (bounds.maxQueue ?? '').trim();
  return {
    max_cost: bounds.maxCost,
    max_time: bounds.maxTime.trim(),
    ...(queue === '' ? {} : { max_queue: queue }),
  };
}

export function launchBoundsFromWire(wire: LaunchBoundsWire): LaunchBounds & { maxQueue: string } {
  return {
    maxCost: wire.max_cost,
    maxTime: wire.max_time,
    maxQueue: wire.max_queue ?? '',
  };
}
