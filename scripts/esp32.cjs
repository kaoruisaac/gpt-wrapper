const { spawnSync } = require('node:child_process');
const { mkdirSync } = require('node:fs');
const { homedir } = require('node:os');
const path = require('node:path');
const readline = require('node:readline/promises');

const root = path.resolve(__dirname, '..');
const sketch = path.join(root, 'ESP32 V2', 'firmware');
const buildDir = path.join(root, '.agent_temp', 'esp32-build');
const board = 'esp32:esp32:XIAO_ESP32S3';
const fqbn = board + ':USBMode=hwcdc,CDCOnBoot=default';
const coreVersion = '3.3.12';
const usage = 'Usage: npm run esp32:build | npm run esp32:upload [-- --port <USB port>] | npm run esp32:monitor [-- --port <USB port>]';

function findCli() {
  const override = process.env.ARDUINO_CLI_PATH;
  const candidates = override ? [override] : [
    'arduino-cli',
    ...(process.platform === 'win32'
      ? [process.env.ProgramFiles, process.env.LOCALAPPDATA && path.join(process.env.LOCALAPPDATA, 'Programs')]
        .filter(Boolean).map(dir => path.join(dir, 'Arduino IDE', 'resources', 'app', 'lib', 'backend', 'resources', 'arduino-cli.exe'))
      : ['/Applications', path.join(homedir(), 'Applications')].map(dir =>
        path.join(dir, 'Arduino IDE.app', 'Contents', 'Resources', 'app', 'lib', 'backend', 'resources', 'arduino-cli'))),
  ];
  for (const candidate of candidates) {
    const result = spawnSync(candidate, ['version'], { cwd: root, encoding: 'utf8', windowsHide: true });
    if (result.status === 0) return candidate;
  }
  throw new Error('Arduino CLI not found. Install Arduino CLI or Arduino IDE, or set ARDUINO_CLI_PATH to the executable.');
}

function run(cli, args, capture = false) {
  const result = spawnSync(cli, args, {
    cwd: root, encoding: 'utf8', windowsHide: true,
    stdio: capture ? ['ignore', 'pipe', 'pipe'] : 'inherit',
    maxBuffer: 32 * 1024 * 1024,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    if (capture && result.stderr) console.error(result.stderr.trim());
    throw new Error('Arduino CLI ' + args.slice(0, 2).join(' ') + ' failed (' + (result.status ?? result.signal) + ').');
  }
  return result.stdout;
}

function checkCore(cli) {
  const { platforms = [] } = JSON.parse(run(cli, ['core', 'list', '--format', 'json'], true));
  const installed = platforms.find(core => core.id === 'esp32:esp32')?.installed_version;
  if (installed !== coreVersion) {
    throw new Error('Required Arduino ESP32 Core: ' + coreVersion + '; installed: ' + (installed || 'none') +
      '. Install this version in Arduino IDE Boards Manager or run arduino-cli core install esp32:esp32@' + coreVersion + ' after configuring the Espressif package index.');
  }
}

function usbPorts(cli) {
  const { detected_ports = [] } = JSON.parse(run(cli, ['board', 'list', '--format', 'json'], true));
  return detected_ports.filter(({ port, matching_boards = [] }) => {
    if (port?.protocol !== 'serial' || !port.address) return false;
    if (process.platform === 'darwin' && port.address.startsWith('/dev/tty.')) return false;
    const props = port.properties || {};
    return Boolean((props.vid && props.pid) || /usb/i.test(port.protocol_label || '') ||
      /\/dev\/(?:cu\.)?usb/i.test(port.address) ||
      matching_boards.some(item => item.fqbn === board));
  });
}

function describe({ port, matching_boards = [] }) {
  const names = matching_boards.map(item => item.name).filter(Boolean).join(', ');
  const props = port.properties || {};
  return [port.address, names || port.label || 'USB serial', props.vid && props.pid ? 'VID:PID ' + props.vid + ':' + props.pid : ''].filter(Boolean).join(' - ');
}

async function selectPort(cli, requested) {
  const ports = usbPorts(cli);
  if (!ports.length) throw new Error('No USB serial ports found. Connect the XIAO ESP32S3 Sense or enter BOOT mode and retry.');
  if (requested) {
    const selected = ports.find(item => item.port.address === requested);
    if (!selected) throw new Error('Requested USB port not detected: ' + requested + '. Available: ' + ports.map(describe).join('; '));
    console.log('Selected: ' + describe(selected));
    return selected;
  }
  if (!process.stdin.isTTY) throw new Error('Interactive terminal required. Use -- --port <verified USB port>.');
  console.log('Confirm the physical board is the XIAO ESP32S3 Sense before selecting its USB port:');
  ports.forEach((item, i) => console.log('  [' + (i + 1) + '] ' + describe(item)));
  const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
  try {
    const answer = (await rl.question('Select port (number, or q to cancel): ')).trim();
    if (!/^\d+$/.test(answer) || !ports[Number(answer) - 1]) throw new Error('Port selection cancelled or invalid.');
    return ports[Number(answer) - 1];
  } finally {
    rl.close();
  }
}

function build(cli) {
  mkdirSync(buildDir, { recursive: true });
  console.log('Building ESP32 V2 firmware...');
  run(cli, ['compile', '--fqbn', fqbn, '--build-path', buildDir, sketch]);
  console.log('Build successful: ' + buildDir);
}

function monitor(cli, port) {
  console.log('Monitoring ' + port + ' at 115200 baud. Press Ctrl+C to stop.');
  run(cli, ['monitor', '--port', port, '--protocol', 'serial', '--config', 'baudrate=115200', '--timestamp']);
}

async function main() {
  const [action, ...args] = process.argv.slice(2);
  if (!['build', 'upload', 'monitor'].includes(action) ||
      (args.length && !(action !== 'build' && args.length === 2 && args[0] === '--port' && args[1].trim() && !args[1].startsWith('-')))) {
    throw new Error(usage);
  }
  const cli = findCli();
  console.log('Arduino CLI: ' + cli);
  if (action === 'monitor') {
    const selected = await selectPort(cli, args[1]);
    return monitor(cli, selected.port.address);
  }
  checkCore(cli);
  if (action === 'build') return build(cli);

  const selected = await selectPort(cli, args[1]);
  build(cli);
  const current = usbPorts(cli).find(item => item.port.address === selected.port.address);
  const oldProps = selected.port.properties || {};
  const newProps = current?.port.properties || {};
  if (!current || ['vid', 'pid', 'serialNumber'].some(key => oldProps[key] && oldProps[key] !== newProps[key])) {
    throw new Error('USB port disappeared or changed during build. Reconnect and select the verified port again.');
  }
  console.log('Uploading ESP32 V2 firmware to ' + current.port.address + ' (no erase-all)...');
  run(cli, ['upload', '--port', current.port.address, '--fqbn', fqbn, '--input-dir', buildDir, sketch]);
  console.log('Upload successful.');
}

main().catch(error => {
  console.error('ESP32: ' + error.message);
  process.exitCode = 1;
});
