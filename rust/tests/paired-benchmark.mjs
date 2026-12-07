const quantile = (values, q) => [...values].sort((a, b) => a - b)[Math.ceil(q * values.length) - 1];
const median = values => quantile(values, 0.5);

export function confidenceInterval(margins) {
  const bootstrap = [];
  const draw = new Array(margins.length);
  if (margins.length <= 5) {
    function enumerate(position) {
      if (position === draw.length) {
        bootstrap.push(median(draw));
        return;
      }
      for (const margin of margins) {
        draw[position] = margin;
        enumerate(position + 1);
      }
    }
    enumerate(0);
  } else {
    let seed = 20_261_204;
    for (let index = 0; index < 20_000; index++) {
      for (let position = 0; position < draw.length; position++) {
        seed = (Math.imul(seed, 1_664_525) + 1_013_904_223) >>> 0;
        draw[position] = margins[Math.floor(seed / 2 ** 32 * margins.length)];
      }
      bootstrap.push(median(draw));
    }
  }
  return [quantile(bootstrap, 0.025), quantile(bootstrap, 0.975)];
}

export function evaluateMargins(margins) {
  const bounds = confidenceInterval(margins);
  return {
    n: margins.length,
    excess_ci95: bounds,
    status: bounds[1] <= 0 ? 'PASS' : bounds[0] > 0 ? 'FAIL' : 'INCONCLUSIVE',
  };
}

export function latencyMargin(rustMilliseconds, nodeMilliseconds, factor) {
  const limit = nodeMilliseconds < 1 ? nodeMilliseconds + 1 : nodeMilliseconds * factor;
  return rustMilliseconds - limit;
}
