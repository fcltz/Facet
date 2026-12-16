use serde::Serialize;

use crate::models::common::OsName;
use crate::models::fingerprint::{FingerprintConfig, FingerprintMode, WebrtcMode};

use super::data::fingerprint_device;

#[derive(Serialize)]
struct MobileFacts<'a> {
    ios: bool,
    gpu: MobileGpuFacts<'a>,
    memory: Option<f64>,
}

#[derive(Serialize)]
struct MobileGpuFacts<'a> {
    vendor: &'a str,
    renderer: &'a str,
}

fn mobile_facts(config: &FingerprintConfig) -> Option<MobileFacts<'static>> {
    if config.mode != FingerprintMode::Emulated {
        return None;
    }
    let device = fingerprint_device(config.os, config.device.as_deref())?;
    Some(MobileFacts {
        ios: config.os == OsName::Ios,
        gpu: MobileGpuFacts {
            vendor: device.gpu.vendor,
            renderer: device.gpu.renderer,
        },
        memory: device.memory,
    })
}

const MOBILE_HELPERS: &str = r#"
    const remove = (object, key) => { try { delete object[key]; } catch {} };
    const patchWebgl = (scope, gpu) => {
      for (const name of ['WebGLRenderingContext', 'WebGL2RenderingContext']) {
        const prototype = scope[name] && scope[name].prototype;
        if (!prototype) continue;
        const original = prototype.getParameter;
        Object.defineProperty(prototype, 'getParameter', {
          configurable: true, enumerable: true, writable: true,
          value: function getParameter(parameter) {
            if (parameter === 0x9245) return gpu.vendor;
            if (parameter === 0x9246) return gpu.renderer;
            return original.apply(this, arguments);
          }
        });
      }
    };"#;

pub fn document_script(config: &FingerprintConfig) -> String {
    let config_json = serde_json::to_string(config).unwrap_or_else(|_| "{}".to_string());
    let mobile_json =
        serde_json::to_string(&mobile_facts(config)).unwrap_or_else(|_| "null".to_string());
    let disable_webrtc = config.webrtc.mode == WebrtcMode::Disabled;
    let _ = disable_webrtc; // included in config_json
    format!(
        r#"(() => {{
    const config = {config_json};
    const mobile = {mobile_json};
    const define = (object, key, value) => Object.defineProperty(object, key, {{
      configurable: true, enumerable: true, get: () => value
    }});{MOBILE_HELPERS}
    if (config.mode === 'emulated') {{
      define(Navigator.prototype, 'platform', config.navigator.platform);
      define(Navigator.prototype, 'maxTouchPoints', config.navigator.maxTouchPoints);
      if (config.navigator.deviceMemory !== null)
        define(Navigator.prototype, 'deviceMemory', config.navigator.deviceMemory);
      for (const key of ['width', 'height', 'availWidth', 'availHeight', 'colorDepth'])
        define(Screen.prototype, key, config.screen[key]);
      define(Screen.prototype, 'pixelDepth', config.screen.colorDepth);
    }}
    if (mobile) {{
      patchWebgl(globalThis, mobile.gpu);
      remove(Navigator.prototype, 'gpu');
      if (mobile.ios) {{
        for (const key of ['userAgentData', 'deviceMemory', 'connection']) remove(Navigator.prototype, key);
        define(Navigator.prototype, 'vendor', 'Apple Computer, Inc.');
        remove(globalThis, 'chrome');
      }}
    }}
    if (config.webrtc.mode === 'disabled') {{
      const blocked = class RTCPeerConnection {{
        constructor() {{ throw new DOMException('WebRTC blocked by this profile', 'NotAllowedError'); }}
      }};
      Object.defineProperty(globalThis, 'RTCPeerConnection', {{ configurable: true, writable: true, value: blocked }});
      if ('webkitRTCPeerConnection' in globalThis)
        Object.defineProperty(globalThis, 'webkitRTCPeerConnection', {{ configurable: true, writable: true, value: blocked }});
    }}
  }})()"#
    )
}

pub fn worker_script(config: &FingerprintConfig) -> String {
    let Some(facts) = mobile_facts(config) else {
        return "undefined".to_string();
    };
    let mobile_json = serde_json::to_string(&facts).unwrap_or_else(|_| "null".to_string());
    format!(
        r#"(() => {{
    const mobile = {mobile_json};
    const define = (object, key, value) => Object.defineProperty(object, key, {{
      configurable: true, enumerable: true, get: () => value
    }});{MOBILE_HELPERS}
    const navigatorPrototype = globalThis.WorkerNavigator && WorkerNavigator.prototype;
    patchWebgl(globalThis, mobile.gpu);
    if (!navigatorPrototype) return;
    remove(navigatorPrototype, 'gpu');
    if (mobile.memory !== null) define(navigatorPrototype, 'deviceMemory', mobile.memory);
    if (mobile.ios) for (const key of ['userAgentData', 'deviceMemory', 'connection']) remove(navigatorPrototype, key);
  }})()"#
    )
}

pub const OBSERVE_FINGERPRINT: &str = r#"(() => ({
  userAgent: navigator.userAgent, platform: navigator.platform,
  languages: Array.from(navigator.languages),
  timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
  hardwareConcurrency: navigator.hardwareConcurrency,
  deviceMemory: navigator.deviceMemory ?? null,
  maxTouchPoints: navigator.maxTouchPoints,
  screen: typeof screen === 'undefined' ? null : {
    width: screen.width, height: screen.height, availWidth: screen.availWidth,
    availHeight: screen.availHeight, pixelRatio: devicePixelRatio, colorDepth: screen.colorDepth
  }
}))()"#;
