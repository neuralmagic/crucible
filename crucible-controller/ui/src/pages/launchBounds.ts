export interface LaunchBounds {
  maxCost: number;
  maxTime: string;
}

export interface LaunchBoundsWire {
  max_cost: number;
  max_time: string;
}

export const LAUNCH_BOUNDS_FIELDS = ['max_cost', 'max_time'] as const;

export function launchBoundsWire(bounds: LaunchBounds): LaunchBoundsWire {
  return {
    max_cost: bounds.maxCost,
    max_time: bounds.maxTime.trim(),
  };
}

export function launchBoundsFromWire(wire: LaunchBoundsWire): LaunchBounds {
  return {
    maxCost: wire.max_cost,
    maxTime: wire.max_time,
  };
}
