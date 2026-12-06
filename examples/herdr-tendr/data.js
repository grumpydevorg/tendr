function describeError(error) {
  if (error && typeof error.message === 'string' && error.message) return error.message;
  if (typeof error === 'string') return error;
  try {
    return JSON.stringify(error) || 'Unknown error';
  } catch (_) {
    return String(error);
  }
}

async function command(exec, executable, args, on) {
  let result;
  try {
    result = await exec(executable, args, { on });
  } catch (error) {
    const detail = describeError(error);
    throw new Error(executable + ': ' + detail);
  }
  if (!result || result.code !== 0) {
    const detail = result && (result.stderr || result.stdout);
    const reason = detail ? String(detail).trim() : 'exit code ' + (result ? result.code : 'unknown');
    throw new Error(executable + ': ' + reason);
  }
  if (typeof result.stdout !== 'string') throw new Error(executable + ': invalid output');
  return result.stdout;
}

function parseJson(text, label) {
  try {
    return JSON.parse(text);
  } catch (_) {
    throw new Error(label + ': invalid JSON');
  }
}

export async function discoverMachines(exec) {
  const output = await command(exec, 'hc', ['machine', 'ls', '--json'], null);
  const data = parseJson(output, 'hc machine list');
  if (!data || !Array.isArray(data.machines)) throw new Error('hc machine list: invalid response');
  const remotes = [];
  for (const machine of data.machines) {
    if (!machine || typeof machine.name !== 'string' || !machine.name ||
        typeof machine.state !== 'string' || typeof machine.temporary !== 'boolean') {
      throw new Error('hc machine list: invalid machine');
    }
    if (!machine.temporary) {
      remotes.push({ key: 'remote:' + machine.name, name: machine.name, on: machine.name, connected: machine.state === 'connected' });
    }
  }
  remotes.sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
  return [{ key: 'local', name: 'Local', on: null, connected: true }, ...remotes];
}

export function category(meta) {
  if (!meta || typeof meta !== 'object') return 'unknown';
  if (meta.status === 'Starting' || meta.status === 'Running') return 'running';
  if (meta.status === 'SpawnFailed' || meta.status === 'SidecarLost' || meta.status === 'DependencyFailed') return 'failed';
  if (meta.status !== 'Exited') return 'unknown';
  if (meta.reason === 'ExitedOk') return 'finished';
  if (meta.reason === 'ExitedError' || meta.reason === 'Killed' || meta.reason === 'KilledForced' ||
      meta.reason === 'TimedOut' || meta.reason === 'SidecarFailed') return 'failed';
  return 'unknown';
}

async function status(exec, on, namespace, name) {
  const text = await command(exec, 'tendr', ['status', '--namespace=' + namespace, '--', name], on);
  const meta = parseJson(text, 'tendr status');
  if (!meta || typeof meta !== 'object' || Array.isArray(meta) || typeof meta.status !== 'string' || !meta.status) {
    throw new Error('tendr status: invalid response');
  }
  return meta;
}

export async function readSessions(exec, machine, previousRows = []) {
  const stale = (error) => ({
    rows: previousRows.map(row => ({ ...row, error })),
    error,
    updatedAt: null,
  });
  if (!machine.connected) return stale('Disconnected');

  let entries;
  try {
    const text = await command(exec, 'tendr', ['list'], machine.on);
    entries = parseJson(text, 'tendr list');
    if (!Array.isArray(entries) || entries.some(entry => !entry ||
        typeof entry.namespace !== 'string' || !entry.namespace ||
        typeof entry.name !== 'string' || !entry.name)) {
      throw new Error('tendr list: invalid response');
    }
    const keys = new Set(entries.map(entry => JSON.stringify([entry.namespace, entry.name])));
    if (keys.size !== entries.length) throw new Error('tendr list: duplicate session');
  } catch (error) {
    return stale(describeError(error));
  }

  const previous = new Map(previousRows.map(row => [row.key, row]));
  const rows = new Array(entries.length);
  let next = 0;
  async function worker() {
    while (next < entries.length) {
      const index = next++;
      const entry = entries[index];
      const key = JSON.stringify([machine.key, entry.namespace, entry.name]);
      const row = {
        key, machineKey: machine.key, machineName: machine.name, on: machine.on,
        namespace: entry.namespace, name: entry.name, meta: null, error: null,
      };
      try {
        row.meta = await status(exec, machine.on, entry.namespace, entry.name);
      } catch (error) {
        const old = previous.get(key);
        row.meta = old ? old.meta : null;
        row.error = describeError(error);
      }
      rows[index] = row;
    }
  }
  await Promise.all(Array.from({ length: Math.min(4, entries.length) }, () => worker()));
  return { rows, error: null, updatedAt: Date.now() };
}

export async function readLog(exec, row) {
  const runId = row.meta && row.meta.run_id;
  if (typeof runId !== 'string' || !runId) throw new Error('Cannot read log without a run ID');
  const text = await command(exec, 'tendr', ['log', '--namespace=' + row.namespace, '--tail', '100', '--raw', '--', row.name], row.on);
  const current = await status(exec, row.on, row.namespace, row.name);
  if (current.run_id !== runId) throw new Error('Session run changed while reading log');
  return text;
}
