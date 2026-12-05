(function () {
  // Capture results are observations, not permanent OS permission grants.
  function outcomeForError(error) {
    if (["NotAllowedError", "PermissionDeniedError"].includes(error?.name)) return "denied";
    if (error?.name === "NotFoundError") return "no-device";
    return "error";
  }

  async function report(ipc, os, outcome) {
    if (os !== "windows") return null;
    try {
      return await ipc.invoke("report-microphone-capture", outcome);
    } catch (error) {
      console.warn("Failed to report microphone capture:", error);
      return null;
    }
  }

  async function open(ipc, os, constraints) {
    try {
      const stream = await navigator.mediaDevices.getUserMedia(constraints);
      // Reporting must not delay recording startup or take ownership of its stream.
      void report(ipc, os, "ok");
      return stream;
    } catch (error) {
      void report(ipc, os, outcomeForError(error));
      throw error;
    }
  }

  async function probe(ipc, os) {
    let stream;
    let outcome = "ok";
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: {
        echoCancellation: false, noiseSuppression: false, autoGainControl: false,
      } });
    } catch (error) {
      outcome = outcomeForError(error);
    } finally {
      stream?.getTracks().forEach((track) => track.stop());
    }
    // Stop the permission probe before any IPC await. Nothing is encoded or uploaded.
    return await report(ipc, os, outcome);
  }

  // --- Microphone priority list ---------------------------------------------
  // The list (Settings) is ordered, each entry { name, enabled }. A device that
  // is not connected keeps its entry; recording uses the topmost ticked entry
  // that is connected now, else the system default.

  // Chromium lists "default" and "communications" as virtual copies of a real
  // device; they are not hardware, so they are never offered or matched.
  function realInputs(devices) {
    return (devices || []).filter((device) =>
      device && device.kind === "audioinput" && device.label &&
      device.deviceId !== "default" && device.deviceId !== "communications");
  }

  function pickDeviceId(devices, list) {
    const inputs = realInputs(devices);
    for (const entry of Array.isArray(list) ? list : []) {
      if (!entry || entry.enabled === false) continue;
      const match = inputs.find((device) => device.label === entry.name);
      if (match) return match.deviceId;
    }
    return null;
  }

  // Add the detected names this list has not seen, at the bottom and unticked
  // (so nothing changes until the user opts a microphone in). Never removes or
  // reorders anything.
  function mergeDetected(list, names) {
    const known = new Set((list || []).map((entry) => entry.name));
    const merged = (list || []).map((entry) => ({ ...entry }));
    let changed = false;
    for (const name of names || []) {
      if (!name || known.has(name)) continue;
      known.add(name);
      merged.push({ name, enabled: false });
      changed = true;
    }
    return { list: merged, changed };
  }

  // Names of the microphones the webview can see. Labels stay empty until the
  // page has capture permission, so unlock them once if needed.
  async function webInputNames() {
    const media = navigator.mediaDevices;
    if (!media?.enumerateDevices) return [];
    let devices = await media.enumerateDevices();
    const inputs = devices.filter((device) => device.kind === "audioinput");
    if (inputs.length && inputs.some((device) => !device.label) && media.getUserMedia) {
      let stream;
      try {
        stream = await media.getUserMedia({ audio: true });
        devices = await media.enumerateDevices();
      } catch {
        // No permission yet: the unnamed devices simply are not listed.
      } finally {
        stream?.getTracks().forEach((track) => track.stop());
      }
    }
    return realInputs(devices).map((device) => device.label);
  }

  // Constraints for one recording: the base ones plus the chosen device, if the
  // priority list picks a connected one. Any failure means "no preference".
  async function preferredConstraints(ipc, base) {
    try {
      const list = await ipc.invoke("get-microphones");
      if (!Array.isArray(list) || !list.some((entry) => entry?.enabled !== false)) return base;
      if (!navigator.mediaDevices?.enumerateDevices) return base;
      const id = pickDeviceId(await navigator.mediaDevices.enumerateDevices(), list);
      if (!id) return base;
      return { ...base, audio: { ...base.audio, deviceId: { exact: id } } };
    } catch (error) {
      console.warn("Microphone preference unavailable:", error);
      return base;
    }
  }

  window.TypeAloudMicrophone = {
    open, probe, report, pickDeviceId, mergeDetected, webInputNames, preferredConstraints,
  };
})();
