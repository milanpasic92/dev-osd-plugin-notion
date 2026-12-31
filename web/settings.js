/* Notion plugin settings page — uses the window.devosd bridge (no direct fetch, CSP self). */
(function () {
  'use strict';

  var NOTION_VERSION = '2026-12-01';
  var API_BASE = 'https://api.notion.com/v1';
  var MAX_BASES = 7;
  var MAX_SORTS = 4;
  var MAX_PAGES = 10;
  var DEFAULT_LIMIT = 5;
  var DEFAULT_REFRESH = 60;
  var CONFIG_KEY = 'notion_config';
  var TOKEN_NAME = 'notion_token';
  var DEVELOPER_CONNECTIONS_URL = 'https://app.notion.com/developers/connections';

  var bridge = window.devosd || null;
  var state = {
    token: null,
    config: { version: 1, bases: [] },
    discovered: [],
    discoveryLoaded: false,
    discoveryLoading: false,
    loadingPreview: {},
    preview: {},
    openMenu: null,
    dirty: false,
    saving: false,
    ready: false
  };

  function $(id) { return document.getElementById(id); }

  function h(tag, attrs) {
    var node = document.createElement(tag);
    if (attrs) {
      Object.keys(attrs).forEach(function (key) {
        var value = attrs[key];
        if (value === null || value === undefined || value === false) return;
        if (key === 'class') node.className = value;
        else if (key === 'text') node.textContent = String(value);
        else if (key === 'value') node.value = value;
        else if (key === 'checked' || key === 'disabled' || key === 'selected') node[key] = Boolean(value);
        else if (key.slice(0, 2) === 'on' && typeof value === 'function') {
          node.addEventListener(key.slice(2), value);
        } else node.setAttribute(key, String(value));
      });
    }
    for (var i = 2; i < arguments.length; i++) {
      appendChild(node, arguments[i]);
    }
    return node;
  }

  function appendChild(node, child) {
    if (child === null || child === undefined || child === false) return;
    if (Array.isArray(child)) {
      child.forEach(function (item) { appendChild(node, item); });
    } else if (child instanceof Node) {
      node.appendChild(child);
    } else {
      node.appendChild(document.createTextNode(String(child)));
    }
  }

  function clampInt(value, min, max, fallback) {
    var number = typeof value === 'number' ? value : Number(String(value === null || value === undefined ? '' : value).trim());
    if (!isFinite(number)) return fallback;
    var rounded = Math.round(number);
    if (rounded < min) return min;
    if (rounded > max) return max;
    return rounded;
  }

  function log(level, message) {
    if (bridge && typeof bridge.log === 'function') {
      try { bridge.log(level, 'Notion settings: ' + message); } catch (err) { /* ignore */ }
    }
  }

  function setNotice(el, text, tone) {
    if (!el) return;
    if (!text) { el.classList.add('hidden'); el.textContent = ''; return; }
    el.textContent = text;
    el.className = 'notice ' + (tone || 'info');
  }

  function showBridgeError(message) {
    var el = $('bridge-error');
    if (!el) return;
    el.textContent = message;
    el.classList.remove('hidden');
  }

  function NotionError(message, code, status, headers) {
    this.name = 'NotionError';
    this.message = message;
    this.code = code || '';
    this.status = status || 0;
    this.headers = headers || {};
  }
  NotionError.prototype = Object.create(Error.prototype);
  NotionError.prototype.constructor = NotionError;

  function formatNotionError(status, code, message) {
    var suffix = code ? ', ' + code : '';
    if (status === 401) {
      return 'Invalid or revoked Notion token (HTTP 401' + suffix + '). Update the token above and test again.';
    }
    if (status === 403) {
      return 'Notion denied access (HTTP 403' + suffix + '). Check the connection capabilities and share the database/page with your connection.';
    }
    if (status === 429) {
      return 'Notion rate limited the request (HTTP 429' + suffix + '). Wait a moment and try again.';
    }
    if (status === 404) {
      return 'Notion resource not found (HTTP 404' + suffix + '). Make sure the database is shared with your connection.';
    }
    var base = 'Notion API error (HTTP ' + status + suffix + ')';
    return message ? base + ': ' + message : base;
  }

  function formatBridgeHttpError(code, message) {
    if (code === 'not_allowed') {
      return 'Host blocked the request (not_allowed): only https://api.notion.com is allowlisted for this plugin.';
    }
    if (code === 'invalid_request') {
      return 'Invalid HTTP request (invalid_request): ' + (message || 'rejected by host');
    }
    if (code === 'timeout') {
      return 'Notion request timed out after 15 seconds. Try again.';
    }
    if (code === 'too_large') {
      return 'Request or response was too large (too_large).';
    }
    if (code === 'network') {
      return 'Network error: ' + (message || 'could not reach api.notion.com');
    }
    return 'Request failed (' + (code || 'error') + '): ' + (message || 'unknown error');
  }

  async function notionRequest(method, path, body, tokenOverride) {
    if (!bridge || !bridge.http || typeof bridge.http.request !== 'function') {
      throw new NotionError('window.devosd.http.request is unavailable. Open this page inside DevOsd.', 'bridge');
    }
    var token = tokenOverride !== undefined ? tokenOverride : state.token;
    if (!token) {
      throw new NotionError('Notion token is not configured. Save a token above first.', 'no_token');
    }
    var headers = {
      'Authorization': 'Bearer ' + token,
      'Notion-Version': NOTION_VERSION,
      'Accept': 'application/json'
    };
    var payload;
    if (body !== undefined && body !== null) {
      headers['Content-Type'] = 'application/json';
      payload = JSON.stringify(body);
    }
    var request = { method: method, url: API_BASE + path, headers: headers };
    if (payload !== undefined) request.body = payload;

    var response;
    try {
      response = await bridge.http.request(request);
    } catch (err) {
      var bridgeMessage = err && err.message ? err.message : String(err);
      var bridgeCode = err && err.code ? String(err.code) : 'bridge';
      throw new NotionError(formatBridgeHttpError(bridgeCode, bridgeMessage), bridgeCode);
    }
    if (!response || response.error) {
      var errCode = response && response.error ? String(response.error) : 'network';
      var errMessage = response && response.message ? String(response.message) : '';
      throw new NotionError(formatBridgeHttpError(errCode, errMessage), errCode);
    }
    var status = Number(response.status) || 0;
    var responseHeaders = response.headers || {};
    var parsed = null;
    if (response.body) {
      try { parsed = JSON.parse(response.body); } catch (err) { parsed = null; }
    }
    if (status >= 200 && status < 300) {
      return { status: status, headers: responseHeaders, body: parsed, raw: response.body || '' };
    }
    var code = parsed && parsed.code ? String(parsed.code) : '';
    var message = parsed && parsed.message ? String(parsed.message) : '';
    var formatted = formatNotionError(status, code, message);
    if (status === 429) {
      var retryAfter = responseHeaders['retry-after'] || responseHeaders['Retry-After'];
      if (retryAfter) formatted += ' (Retry-After: ' + retryAfter + ')';
    }
    throw new NotionError(formatted, code || ('http_' + status), status, responseHeaders);
  }

  function plainTextFromRich(value) {
    if (typeof value === 'string') return value.trim();
    if (!Array.isArray(value)) return '';
    var out = '';
    value.forEach(function (item) {
      if (!item || typeof item !== 'object') return;
      if (typeof item.plain_text === 'string') out += item.plain_text;
      else if (item.text && typeof item.text.content === 'string') out += item.text.content;
      else if (item.equation && typeof item.equation.expression === 'string') out += item.equation.expression;
    });
    return out.trim();
  }

  function parseProperties(rawProperties) {
    if (!rawProperties || typeof rawProperties !== 'object' || Array.isArray(rawProperties)) return [];
    var out = [];
    Object.keys(rawProperties).forEach(function (name) {
      var cfg = rawProperties[name];
      if (!cfg || typeof cfg !== 'object') {
        out.push({ name: name, type: '', options: [] });
        return;
      }
      var type = typeof cfg.type === 'string' ? cfg.type : '';
      var options = [];
      if (type === 'select' || type === 'status' || type === 'multi_select') {
        var section = cfg[type];
        var rawOptions = section && Array.isArray(section.options) ? section.options : [];
        var seen = {};
        rawOptions.forEach(function (option) {
          if (!option || typeof option.name !== 'string') return;
          var optionName = option.name.trim();
          if (!optionName || seen[optionName]) return;
          seen[optionName] = true;
          options.push(optionName);
        });
      }
      out.push({ name: name, type: type, options: options });
    });
    return out;
  }

  function normalizeDiscoveredEntry(item, fallbackTitle) {
    if (!item || typeof item !== 'object') return null;
    var id = typeof item.id === 'string' ? item.id.trim() : '';
    if (!id) return null;
    var title = plainTextFromRich(item.title);
    if (!title && typeof item.name === 'string') title = item.name.trim();
    if (!title && fallbackTitle) title = fallbackTitle;
    return {
      id: id,
      title: title,
      url: typeof item.url === 'string' ? item.url : '',
      object: typeof item.object === 'string' ? item.object : '',
      properties: parseProperties(item.properties)
    };
  }

  function collectDiscovered(item, byId) {
    if (!item || typeof item !== 'object') return;
    var entries = [];
    if (item.object === 'database') {
      var databaseTitle = plainTextFromRich(item.title);
      var dataSources = Array.isArray(item.data_sources) ? item.data_sources : [];
      dataSources.forEach(function (source) {
        if (!source || typeof source !== 'object') return;
        var merged = {
          id: source.id,
          object: 'data_source',
          title: source.title || source.name || (databaseTitle ? [{ plain_text: databaseTitle }] : []),
          url: source.url || item.url || '',
          properties: source.properties || item.properties
        };
        var entry = normalizeDiscoveredEntry(merged, databaseTitle);
        if (entry) entries.push(entry);
      });
      if (!entries.length) {
        var databaseEntry = normalizeDiscoveredEntry(item, databaseTitle);
        if (databaseEntry) entries.push(databaseEntry);
      }
    } else {
      var direct = normalizeDiscoveredEntry(item, '');
      if (direct) entries.push(direct);
    }
    entries.forEach(function (entry) {
      var existing = byId[entry.id];
      if (!existing) {
        byId[entry.id] = entry;
        return;
      }
      if (!existing.title && entry.title) existing.title = entry.title;
      if (!existing.url && entry.url) existing.url = entry.url;
      if (entry.properties.length > existing.properties.length) existing.properties = entry.properties;
    });
  }

  function findMeta(id) {
    for (var i = 0; i < state.discovered.length; i++) {
      if (state.discovered[i].id === id) return state.discovered[i];
    }
    return null;
  }

  function findBase(id) {
    for (var i = 0; i < state.config.bases.length; i++) {
      if (state.config.bases[i].id === id) return state.config.bases[i];
    }
    return null;
  }

  function normalizeSortDirection(value) {
    var text = String(value || '').trim().toLowerCase();
    if (text === 'asc' || text === 'ascending') return 'ascending';
    if (text === 'desc' || text === 'descending') return 'descending';
    return '';
  }

  function normalizeLoadedBase(raw) {
    if (!raw || typeof raw !== 'object' || typeof raw.id !== 'string' || !raw.id.trim()) return null;
    var columns = Array.isArray(raw.columns)
      ? raw.columns.filter(function (item) { return typeof item === 'string' && item.trim(); }).map(function (item) { return item.trim(); })
      : null;
    if (columns) {
      var seenColumns = {};
      columns = columns.filter(function (name) {
        if (seenColumns[name]) return false;
        seenColumns[name] = true;
        return true;
      });
    }
    var sorts = [];
    if (Array.isArray(raw.sorts)) {
      var seenSorts = {};
      raw.sorts.forEach(function (sort) {
        if (!sort || typeof sort !== 'object' || typeof sort.property !== 'string') return;
        var property = sort.property.trim();
        var direction = normalizeSortDirection(sort.direction);
        if (!property || !direction || seenSorts[property]) return;
        if (sorts.length >= MAX_SORTS) return;
        seenSorts[property] = true;
        sorts.push({ property: property, direction: direction });
      });
    }
    var filters = [];
    if (Array.isArray(raw.filters)) {
      raw.filters.forEach(function (filter) {
        if (!filter || typeof filter !== 'object' || typeof filter.property !== 'string') return;
        var property = filter.property.trim();
        if (!property) return;
        var value = filter.value;
        if (typeof value === 'string') {
          value = value.trim();
          if (!value) return;
        } else if (typeof value !== 'boolean' && typeof value !== 'number') {
          return;
        }
        if (typeof value === 'number' && !isFinite(value)) return;
        filters.push({ property: property, value: value });
      });
    }
    return {
      id: raw.id.trim(),
      title: typeof raw.title === 'string' ? raw.title.trim() : '',
      title_property: typeof raw.title_property === 'string' ? raw.title_property.trim() : '',
      columns: columns,
      sorts: sorts,
      filters: filters,
      section_title: typeof raw.section_title === 'string' ? raw.section_title.trim() : '',
      limit: clampInt(raw.limit, 1, 50, DEFAULT_LIMIT),
      refresh_seconds: clampInt(raw.refresh_seconds, 10, 300, DEFAULT_REFRESH)
    };
  }

  function normalizeLoadedConfig(raw) {
    var parsed = raw;
    if (typeof raw === 'string') {
      if (!raw.trim()) return { version: 1, bases: [] };
      try { parsed = JSON.parse(raw); } catch (err) {
        setSaveStatus('Stored notion_config is not valid JSON; starting with an empty configuration.', 'warn');
        return { version: 1, bases: [] };
      }
    }
    if (!parsed || typeof parsed !== 'object' || !Array.isArray(parsed.bases)) {
      return { version: 1, bases: [] };
    }
    var bases = [];
    var seen = {};
    parsed.bases.forEach(function (item) {
      var base = normalizeLoadedBase(item);
      if (!base || seen[base.id]) return;
      seen[base.id] = true;
      if (bases.length >= MAX_BASES) return;
      bases.push(base);
    });
    return { version: 1, bases: bases };
  }

  function ensureBaseDefaults(base) {
    var meta = findMeta(base.id);
    if (!meta) return false;
    var changed = false;
    var titleProps = meta.properties.filter(function (prop) { return prop.type === 'title'; });
    if (titleProps.length) {
      var validTitle = titleProps.some(function (prop) { return prop.name === base.title_property; });
      if (!validTitle) {
        base.title_property = titleProps[0].name;
        changed = true;
      }
    }
    if (!Array.isArray(base.columns)) {
      base.columns = meta.properties
        .filter(function (prop) { return prop.type !== 'title' && prop.name !== base.title_property; })
        .map(function (prop) { return prop.name; });
      changed = true;
    }
    if (!base.title && meta.title) {
      base.title = meta.title;
      changed = true;
    }
    return changed;
  }

  function titlePropertyName(base, meta) {
    if (base.title_property) return base.title_property;
    if (meta) {
      var found = meta.properties.filter(function (prop) { return prop.type === 'title'; })[0];
      if (found) return found.name;
    }
    return '';
  }

  function updateTokenUi() {
    var status = $('token-status');
    if (!status) return;
    if (state.token) {
      status.textContent = 'Configured';
      status.className = 'badge ok';
    } else {
      status.textContent = 'Not configured';
      status.className = 'badge warn';
    }
  }

  function setSaveStatus(text, tone) {
    var el = $('save-status');
    if (!el) return;
    el.textContent = text;
    el.className = 'save-status ' + (tone || 'muted');
  }

  function markDirty() {
    state.dirty = true;
    updateDirtyUi();
  }

  function updateDirtyUi() {
    var indicator = $('dirty-indicator');
    if (indicator) indicator.classList.toggle('hidden', !state.dirty);
  }

  function updateSaveButton() {
    var button = $('save-config');
    if (!button) return;
    button.disabled = state.saving || !state.ready;
    button.textContent = state.saving ? 'Saving…' : 'Save & Apply';
  }

  function updateActionButtons() {
    var loadButton = $('load-databases');
    if (loadButton) {
      loadButton.disabled = state.discoveryLoading || !state.token;
      loadButton.textContent = state.discoveryLoading ? 'Loading…' : 'Load databases';
    }
    var closeButton = $('close-settings');
    if (closeButton) closeButton.disabled = false;
  }

  function renderCounts() {
    var count = $('database-count');
    if (count) {
      count.textContent = state.config.bases.length + ' / ' + MAX_BASES + ' selected';
      count.className = 'badge ' + (state.config.bases.length >= MAX_BASES ? 'warn' : (state.config.bases.length ? 'ok' : 'neutral'));
    }
  }

  function addBase(entry) {
    if (findBase(entry.id) || state.config.bases.length >= MAX_BASES) return;
    var titleProps = entry.properties.filter(function (prop) { return prop.type === 'title'; });
    var titleProp = titleProps.length ? titleProps[0].name : '';
    var columns = entry.properties
      .filter(function (prop) { return prop.type !== 'title' && prop.name !== titleProp; })
      .map(function (prop) { return prop.name; });
    state.config.bases.push({
      id: entry.id,
      title: entry.title || '',
      title_property: titleProp,
      columns: columns,
      sorts: [],
      filters: [],
      section_title: '',
      limit: DEFAULT_LIMIT,
      refresh_seconds: DEFAULT_REFRESH
    });
    markDirty();
    renderAll();
  }

  function removeBase(id) {
    state.config.bases = state.config.bases.filter(function (base) { return base.id !== id; });
    delete state.preview[id];
    if (state.openMenu && state.openMenu.baseId === id) state.openMenu = null;
    markDirty();
    renderAll();
  }

  function renderDbList() {
    var container = $('db-list');
    if (!container) return;
    container.innerHTML = '';
    var filterText = ($('db-filter') && $('db-filter').value ? $('db-filter').value : '').trim().toLowerCase();
    var selectedIds = {};
    state.config.bases.forEach(function (base) { selectedIds[base.id] = true; });

    var discoveredIds = {};
    state.discovered.forEach(function (entry) { discoveredIds[entry.id] = true; });

    var shown = state.discovered.filter(function (entry) {
      if (!filterText) return true;
      return entry.title.toLowerCase().indexOf(filterText) !== -1 || entry.id.toLowerCase().indexOf(filterText) !== -1;
    });

    shown.forEach(function (entry) {
      var selected = Boolean(selectedIds[entry.id]);
      var checkbox = h('input', {
        type: 'checkbox',
        checked: selected,
        disabled: !selected && state.config.bases.length >= MAX_BASES,
        'aria-label': 'Select database ' + (entry.title || entry.id),
        onchange: function (event) {
          if (event.target.checked) addBase(entry);
          else removeBase(entry.id);
        }
      });
      var metaText = entry.id + (entry.properties.length ? ' · ' + entry.properties.length + ' properties' : ' · metadata unavailable');
      container.appendChild(h('label', { class: 'db-item' },
        checkbox,
        h('span', null,
          h('div', { class: 'db-name', text: entry.title || ('Untitled (' + entry.id.slice(0, 8) + ')') }),
          h('div', { class: 'db-meta', text: metaText })
        )
      ));
    });

    state.config.bases.forEach(function (base) {
      if (discoveredIds[base.id]) return;
      if (filterText && base.id.toLowerCase().indexOf(filterText) === -1 && (base.title || '').toLowerCase().indexOf(filterText) === -1) return;
      var checkbox = h('input', {
        type: 'checkbox',
        checked: true,
        'aria-label': 'Remove database ' + base.id,
        onchange: function () { removeBase(base.id); }
      });
      container.appendChild(h('label', { class: 'db-item missing' },
        checkbox,
        h('span', null,
          h('div', { class: 'db-name', text: base.title || ('Untitled (' + base.id.slice(0, 8) + ')') }),
          h('div', { class: 'db-meta', text: base.id + ' · selected (load databases to refresh metadata)' })
        )
      ));
    });

    if (!shown.length && !state.config.bases.some(function (base) { return !discoveredIds[base.id]; })) {
      container.appendChild(h('div', { class: 'muted small', text: state.discoveryLoaded ? 'No matching databases.' : 'No databases loaded yet.' }));
    }
  }

  function describeFilterValue(prop, value) {
    var type = prop ? prop.type : '';
    if (type === 'checkbox') return (value === true || value === 'true') ? 'is true' : 'is false';
    if (type === 'number' || type === 'unique_id') return '= ' + String(value);
    if (type === 'date') return '= ' + String(value);
    if (type === 'multi_select') return 'contains "' + String(value) + '"';
    if (type === 'title' || type === 'rich_text') return 'contains "' + String(value) + '"';
    if (type === 'relation' || type === 'people') return 'contains ' + String(value);
    return '= ' + String(value);
  }

  function flattenRichText(value) {
    return plainTextFromRich(value);
  }

  function inferPropertyType(prop) {
    if (prop && typeof prop.type === 'string' && prop.type) return prop.type;
    var keys = ['title', 'rich_text', 'select', 'status', 'multi_select', 'date', 'number',
      'checkbox', 'formula', 'rollup', 'relation', 'people', 'files', 'unique_id', 'url',
      'email', 'phone_number', 'created_time', 'last_edited_time', 'created_by', 'last_edited_by'];
    if (prop && typeof prop === 'object') {
      for (var i = 0; i < keys.length; i++) {
        if (Object.prototype.hasOwnProperty.call(prop, keys[i])) return keys[i];
      }
    }
    return '';
  }

  function flattenProperty(prop) {
    if (!prop || typeof prop !== 'object') return '';
    var type = inferPropertyType(prop);
    switch (type) {
      case 'title': return flattenRichText(prop.title);
      case 'rich_text': return flattenRichText(prop.rich_text);
      case 'select': return prop.select && prop.select.name ? String(prop.select.name) : '';
      case 'status': return prop.status && prop.status.name ? String(prop.status.name) : '';
      case 'multi_select':
        return Array.isArray(prop.multi_select)
          ? prop.multi_select.map(function (item) { return item && item.name ? item.name : ''; }).filter(Boolean).join(', ')
          : '';
      case 'date':
        if (!prop.date) return '';
        var start = prop.date.start || '';
        var end = prop.date.end || '';
        return end ? start + ' → ' + end : start;
      case 'number':
        return prop.number === null || prop.number === undefined ? '' : String(prop.number);
      case 'checkbox': return prop.checkbox ? 'Yes' : 'No';
      case 'formula':
        if (!prop.formula) return '';
        if (prop.formula.type === 'boolean') return prop.formula.boolean ? 'Yes' : 'No';
        if (prop.formula.type === 'date' && prop.formula.date) return prop.formula.date.start || '';
        if (prop.formula.type === 'string') return prop.formula.string || '';
        if (prop.formula.type === 'number') return prop.formula.number === null || prop.formula.number === undefined ? '' : String(prop.formula.number);
        return '';
      case 'rollup':
        if (!prop.rollup) return '';
        if (prop.rollup.type === 'number') return prop.rollup.number === null || prop.rollup.number === undefined ? '' : String(prop.rollup.number);
        if (prop.rollup.type === 'date' && prop.rollup.date) return prop.rollup.date.start || '';
        if (prop.rollup.type === 'array') {
          return (prop.rollup.array || []).map(function (item) { return flattenProperty(item); }).filter(Boolean).join(', ');
        }
        return '';
      case 'relation':
        return Array.isArray(prop.relation) ? prop.relation.map(function (item) { return item && item.id ? item.id : ''; }).filter(Boolean).join(', ') : '';
      case 'people':
        return Array.isArray(prop.people) ? prop.people.map(function (item) {
          if (!item) return '';
          return item.name || item.person && item.person.email || item.id || '';
        }).filter(Boolean).join(', ') : '';
      case 'files':
        return Array.isArray(prop.files) ? prop.files.map(function (item) { return item && item.name ? item.name : ''; }).filter(Boolean).join(', ') : '';
      case 'unique_id':
        if (!prop.unique_id) return '';
        return (prop.unique_id.prefix ? prop.unique_id.prefix + '-' : '') + (prop.unique_id.number === null || prop.unique_id.number === undefined ? '' : prop.unique_id.number);
      case 'created_by':
      case 'last_edited_by':
        return prop[type] ? (prop[type].name || prop[type].id || '') : '';
      default:
        if (prop[type] !== undefined && prop[type] !== null && typeof prop[type] !== 'object') return String(prop[type]);
        return '';
    }
  }

  function buildNotionFilter(prop, value) {
    var name = prop.name;
    var type = prop.type;
    function textValue() {
      var text = typeof value === 'string' ? value.trim() : String(value === undefined || value === null ? '' : value).trim();
      if (!text) throw new Error('Filter value for "' + name + '" is empty.');
      return text;
    }
    switch (type) {
      case 'title': return { property: name, title: { contains: textValue() } };
      case 'rich_text': return { property: name, rich_text: { contains: textValue() } };
      case 'select': return { property: name, select: { equals: textValue() } };
      case 'status': return { property: name, status: { equals: textValue() } };
      case 'multi_select': return { property: name, multi_select: { contains: textValue() } };
      case 'date': return { property: name, date: { equals: textValue() } };
      case 'relation': return { property: name, relation: { contains: textValue() } };
      case 'people': return { property: name, people: { contains: textValue() } };
      case 'number': {
        var number = typeof value === 'number' ? value : Number(String(value).trim());
        if (!isFinite(number)) throw new Error('Filter value for number property "' + name + '" must be a number.');
        return { property: name, number: { equals: number } };
      }
      case 'checkbox': {
        var checked;
        if (value === true || value === false) checked = value;
        else {
          var text = String(value).trim().toLowerCase();
          if (text === 'true' || text === 'yes' || text === '1') checked = true;
          else if (text === 'false' || text === 'no' || text === '0') checked = false;
          else throw new Error('Filter value for checkbox property "' + name + '" must be true/false.');
        }
        return { property: name, checkbox: { equals: checked } };
      }
      case 'unique_id': {
        var idNumber = typeof value === 'number' ? value : Number(String(value).trim());
        if (!isFinite(idNumber) || Math.floor(idNumber) !== idNumber) throw new Error('Filter value for unique_id property "' + name + '" must be an integer.');
        return { property: name, unique_id: { equals: idNumber } };
      }
      default:
        throw new Error('Filter on property "' + name + '" (type "' + (type || 'unknown') + '") is not supported.');
    }
  }

  function applySort(base, property, direction) {
    var existing = null;
    base.sorts.forEach(function (sort) { if (sort.property === property) existing = sort; });
    if (existing) {
      existing.direction = direction;
      return;
    }
    if (base.sorts.length >= MAX_SORTS) return;
    base.sorts.push({ property: property, direction: direction });
  }

  function removeSort(base, property) {
    base.sorts = base.sorts.filter(function (sort) { return sort.property !== property; });
  }

  function buildFilterControl(prop) {
    var type = prop.type;
    if ((type === 'select' || type === 'status' || type === 'multi_select') && prop.options.length) {
      var select = h('select', { 'aria-label': 'Filter value for ' + prop.name });
      prop.options.forEach(function (option) {
        select.appendChild(h('option', { value: option, text: option }));
      });
      return { node: select, kind: 'select' };
    }
    if (type === 'checkbox') {
      var checkboxSelect = h('select', { 'aria-label': 'Filter value for ' + prop.name },
        h('option', { value: 'true', text: 'true (checked)' }),
        h('option', { value: 'false', text: 'false (unchecked)' })
      );
      return { node: checkboxSelect, kind: 'checkbox' };
    }
    if (type === 'date') return { node: h('input', { type: 'date', 'aria-label': 'Filter value for ' + prop.name }), kind: 'date' };
    if (type === 'number') return { node: h('input', { type: 'number', step: 'any', placeholder: 'Number', 'aria-label': 'Filter value for ' + prop.name }), kind: 'number' };
    if (type === 'unique_id') return { node: h('input', { type: 'number', step: '1', placeholder: 'Integer ID', 'aria-label': 'Filter value for ' + prop.name }), kind: 'unique_id' };
    if (type === 'title' || type === 'rich_text') return { node: h('input', { type: 'text', placeholder: 'Contains text…', 'aria-label': 'Filter value for ' + prop.name }), kind: 'text' };
    if (type === 'select' || type === 'status' || type === 'multi_select') return { node: h('input', { type: 'text', placeholder: 'Option value', 'aria-label': 'Filter value for ' + prop.name }), kind: 'text' };
    if (type === 'relation' || type === 'people') return { node: h('input', { type: 'text', placeholder: 'Page/user ID (best effort)', 'aria-label': 'Filter value for ' + prop.name }), kind: 'relation' };
    return null;
  }

  function buildColumnMenu(base, meta, prop, th) {
    var menu = h('div', { class: 'col-menu', role: 'dialog', 'aria-label': 'Column options for ' + prop.name });
    menu.addEventListener('click', function (event) { event.stopPropagation(); });

    var sortSection = h('div', { class: 'menu-section' },
      h('div', { class: 'menu-title', text: 'Sort' })
    );
    var existingSort = null;
    base.sorts.forEach(function (sort) { if (sort.property === prop.name) existingSort = sort; });
    var sortLimitReached = !existingSort && base.sorts.length >= MAX_SORTS;
    sortSection.appendChild(h('div', { class: 'menu-buttons' },
      h('button', {
        type: 'button', class: 'tiny', disabled: sortLimitReached,
        text: 'Sort ascending',
        onclick: function () {
          applySort(base, prop.name, 'ascending');
          state.openMenu = null;
          markDirty();
          renderBases();
        }
      }),
      h('button', {
        type: 'button', class: 'tiny', disabled: sortLimitReached,
        text: 'Sort descending',
        onclick: function () {
          applySort(base, prop.name, 'descending');
          state.openMenu = null;
          markDirty();
          renderBases();
        }
      }),
      h('button', {
        type: 'button', class: 'tiny', disabled: !existingSort,
        text: 'Remove sort',
        onclick: function () {
          removeSort(base, prop.name);
          state.openMenu = null;
          markDirty();
          renderBases();
        }
      })
    ));
    if (sortLimitReached) {
      sortSection.appendChild(h('div', { class: 'hint', text: 'Maximum ' + MAX_SORTS + ' sorts — remove one first.' }));
    } else if (existingSort) {
      sortSection.appendChild(h('div', { class: 'hint', text: 'Active: ' + (existingSort.direction === 'ascending' ? 'ascending ▲' : 'descending ▼') }));
    }

    var filterSection = h('div', { class: 'menu-section' },
      h('div', { class: 'menu-title', text: 'Filter by value' })
    );
    var control = buildFilterControl(prop);
    var menuError = h('div', { class: 'menu-error' });
    if (!control) {
      filterSection.appendChild(h('div', { class: 'hint', text: 'Filter not supported for “' + (prop.type || 'unknown') + '” properties.' }));
    } else {
      if (prop.type === 'relation' || prop.type === 'people') {
        filterSection.appendChild(h('div', { class: 'hint', text: 'Relations/people filters contain an ID (best effort).' }));
      }
      filterSection.appendChild(control.node);
      filterSection.appendChild(h('div', { class: 'menu-buttons' },
        h('button', {
          type: 'button', class: 'tiny primary', text: 'Add filter (AND)',
          onclick: function () {
            var raw = control.node.value;
            var parsed;
            if (control.kind === 'checkbox') {
              parsed = raw === 'true';
            } else if (control.kind === 'number' || control.kind === 'unique_id') {
              if (String(raw).trim() === '') {
                menuError.textContent = 'Enter a number first.';
                return;
              }
              parsed = Number(String(raw).trim());
              if (!isFinite(parsed)) { menuError.textContent = 'Enter a valid number.'; return; }
              if (control.kind === 'unique_id' && Math.floor(parsed) !== parsed) {
                menuError.textContent = 'unique_id filter needs an integer.';
                return;
              }
            } else if (control.kind === 'select') {
              parsed = String(raw);
            } else {
              parsed = String(raw || '').trim();
              if (!parsed) { menuError.textContent = 'Enter a value first.'; return; }
            }
            if (base.filters.length >= 16) { menuError.textContent = 'Maximum 16 filters per database.'; return; }
            base.filters.push({ property: prop.name, value: parsed });
            state.openMenu = null;
            markDirty();
            renderBases();
          }
        })
      ));
      filterSection.appendChild(h('div', { class: 'hint', text: 'Multiple filters are combined with AND.' }));
    }
    filterSection.appendChild(menuError);

    menu.appendChild(sortSection);
    menu.appendChild(filterSection);
    return menu;
  }

  function buildTableCell(col, page) {
    var properties = page && typeof page.properties === 'object' && page.properties ? page.properties : {};
    var value = flattenProperty(properties[col.name]);
    if (!value) return '';
    return value;
  }

  function renderBaseCard(base) {
    var meta = findMeta(base.id);
    var card = h('section', { class: 'card base-card', 'aria-label': 'Database settings ' + base.id });
    var displayTitle = base.title || (meta && meta.title) || ('Untitled (' + base.id.slice(0, 8) + ')');

    card.appendChild(h('div', { class: 'base-head' },
      h('div', null,
        h('div', { class: 'base-title', text: displayTitle }),
        h('div', { class: 'base-id', text: base.id })
      ),
      h('button', { type: 'button', class: 'danger tiny', text: 'Remove', title: 'Remove this database from the OSD', onclick: function () { removeBase(base.id); } })
    ));

    if (!meta) {
      card.appendChild(h('div', { class: 'notice warn', text: 'Property metadata is unavailable for this database. Click “Load databases” to refresh its schema (columns, title property, sort/filter menus).' }));
    }

    var titleProps = meta ? meta.properties.filter(function (prop) { return prop.type === 'title'; }) : [];
    var titlePropName = titlePropertyName(base, meta);
    var schemaProps = meta ? meta.properties : [];

    var sectionTitleInput = h('input', {
      type: 'text', value: base.section_title || '', maxlength: '64',
      placeholder: displayTitle, 'aria-label': 'Section title for ' + displayTitle,
      oninput: function (event) { base.section_title = event.target.value; markDirty(); }
    });
    var limitInput = h('input', {
      type: 'number', min: '1', max: '50', step: '1', value: String(base.limit),
      'aria-label': 'Row limit for ' + displayTitle,
      onchange: function (event) {
        base.limit = clampInt(event.target.value, 1, 50, DEFAULT_LIMIT);
        event.target.value = String(base.limit);
        markDirty();
      }
    });
    var refreshInput = h('input', {
      type: 'number', min: '10', max: '300', step: '10', value: String(base.refresh_seconds),
      'aria-label': 'Refresh seconds for ' + displayTitle,
      onchange: function (event) {
        base.refresh_seconds = clampInt(event.target.value, 10, 300, DEFAULT_REFRESH);
        event.target.value = String(base.refresh_seconds);
        markDirty();
      }
    });
    var grid = h('div', { class: 'base-grid' },
      h('div', { class: 'field wide' }, h('label', { text: 'Section title' }), sectionTitleInput),
      h('div', { class: 'field' }, h('label', { text: 'Row limit (1–50)' }), limitInput),
      h('div', { class: 'field' }, h('label', { text: 'Refresh seconds (10–300)' }), refreshInput)
    );

    if (meta) {
      var titleSelect;
      if (titleProps.length) {
        titleSelect = h('select', {
          'aria-label': 'Title property for ' + displayTitle,
          onchange: function (event) {
            base.title_property = event.target.value;
            markDirty();
            renderBases();
          }
        });
        titleProps.forEach(function (prop) {
          titleSelect.appendChild(h('option', { value: prop.name, text: prop.name, selected: prop.name === titlePropName }));
        });
      } else {
        titleSelect = h('div', { class: 'muted small', text: 'No title-type property found in this database schema.' });
      }
      grid.appendChild(h('div', { class: 'field' }, h('label', { text: 'Title property (always first)' }), titleSelect));
    }
    card.appendChild(grid);

    var columnsBox = h('div', { class: 'columns-box' });
    columnsBox.appendChild(h('div', { class: 'cols-title', text: 'Columns — all properties listed; title always shown first' }));
    if (meta) {
      var checkList = h('div', { class: 'col-check-list' });
      function orderedColumnNames() {
        var names = [];
        schemaProps.forEach(function (prop) {
          if (prop.name === titlePropName) return;
          names.push(prop.name);
        });
        base.columns.forEach(function (name) {
          if (name !== titlePropName && names.indexOf(name) === -1) names.push(name);
        });
        return names;
      }
      function applyColumnToggle(propName, checked) {
        var current = orderedColumnNames().filter(function (name) {
          if (name === propName) return checked;
          return base.columns.indexOf(name) !== -1;
        });
        base.columns = current;
        markDirty();
        renderBases();
      }
      if (titlePropName) {
        checkList.appendChild(h('label', { class: 'col-check fixed' },
          h('input', { type: 'checkbox', checked: true, disabled: true }),
          h('span', { text: titlePropName }),
          h('span', { class: 'type', text: '(title — always shown)' })
        ));
      }
      orderedColumnNames().forEach(function (name) {
        var prop = schemaProps.filter(function (item) { return item.name === name; })[0] || null;
        var checked = base.columns.indexOf(name) !== -1;
        checkList.appendChild(h('label', { class: 'col-check' },
          h('input', {
            type: 'checkbox', checked: checked,
            onchange: function (event) { applyColumnToggle(name, event.target.checked); }
          }),
          h('span', { text: name }),
          h('span', { class: 'type', text: prop ? '(' + (prop.type || 'unknown') + ')' : '(not in schema)' })
        ));
      });
      columnsBox.appendChild(checkList);
    } else {
      var saved = Array.isArray(base.columns) ? base.columns : [];
      columnsBox.appendChild(h('div', { class: 'columns-list-note', text: saved.length ? 'Saved columns: ' + saved.join(', ') : 'Saved columns: title only (metadata unavailable).' }));
    }
    card.appendChild(columnsBox);

    // Active sorts and filters badges.
    var sortsRow = h('div', { class: 'badges' }, h('span', { class: 'badges-label', text: 'Sorts:' }));
    if (!base.sorts.length) sortsRow.appendChild(h('span', { class: 'muted small', text: 'none' }));
    base.sorts.forEach(function (sort, index) {
      sortsRow.appendChild(h('span', { class: 'chip sort' },
        h('span', { class: 'chip-text', text: (index + 1) + '. ' + sort.property + ' ' + (sort.direction === 'ascending' ? '▲ asc' : '▼ desc') }),
        h('button', {
          type: 'button', title: 'Remove sort on ' + sort.property, 'aria-label': 'Remove sort on ' + sort.property,
          text: '×',
          onclick: function () { removeSort(base, sort.property); markDirty(); renderBases(); }
        })
      ));
    });
    card.appendChild(sortsRow);

    var filtersRow = h('div', { class: 'badges' }, h('span', { class: 'badges-label', text: 'Filters (AND):' }));
    if (!base.filters.length) filtersRow.appendChild(h('span', { class: 'muted small', text: 'none' }));
    base.filters.forEach(function (filter, index) {
      var prop = meta ? meta.properties.filter(function (item) { return item.name === filter.property; })[0] : null;
      filtersRow.appendChild(h('span', { class: 'chip filter' },
        h('span', { class: 'chip-text', text: filter.property + ' ' + describeFilterValue(prop, filter.value) }),
        h('button', {
          type: 'button', title: 'Remove filter on ' + filter.property, 'aria-label': 'Remove filter on ' + filter.property,
          text: '×',
          onclick: function () {
            base.filters.splice(index, 1);
            markDirty();
            renderBases();
          }
        })
      ));
    });
    card.appendChild(filtersRow);

    // Table toolbar with explicit preview fetch.
    var previewState = state.preview[base.id];
    var previewButton = h('button', {
      type: 'button',
      text: previewState && previewState.rows && previewState.rows.length ? 'Reload preview' : 'Load preview',
      disabled: !meta || !state.token || Boolean(state.loadingPreview[base.id]),
      title: !state.token ? 'Save a token first' : (!meta ? 'Load databases first' : 'Fetch up to row limit rows (1 API call)'),
      onclick: function () { loadPreview(base); }
    });
    var previewStatus = h('span', { class: 'preview-status muted small' });
    if (state.loadingPreview[base.id]) previewStatus.textContent = 'Loading…';
    else if (previewState && previewState.error) previewStatus.textContent = '';
    else if (previewState && previewState.rows) previewStatus.textContent = previewState.rows.length + ' preview row(s) loaded';
    else previewStatus.textContent = 'No preview loaded';
    card.appendChild(h('div', { class: 'table-toolbar' },
      h('span', { class: 'hint', text: 'Click a column header to sort/filter. Dimmed columns are hidden from OSD rows.' }),
      h('div', { class: 'row' }, previewButton, previewStatus)
    ));

    // Build table columns: title first, then all properties in schema order.
    var cols = [];
    if (meta) {
      var firstTitle = titlePropName || 'Title';
      var titleProp = schemaProps.filter(function (prop) { return prop.name === firstTitle; })[0] || null;
      cols.push({ name: firstTitle, isTitle: true, prop: titleProp });
      schemaProps.forEach(function (prop) {
        if (prop.name === firstTitle) return;
        cols.push({ name: prop.name, isTitle: prop.type === 'title', prop: prop });
      });
    } else {
      cols.push({ name: titlePropName || 'Title', isTitle: true, prop: null });
      (base.columns || []).forEach(function (name) {
        if (!cols.some(function (col) { return col.name === name; })) cols.push({ name: name, isTitle: false, prop: null });
      });
    }

    var table = h('table', { class: 'data-table' });
    var thead = h('thead');
    var headerRow = h('tr');
    cols.forEach(function (col) {
      var enabled = col.isTitle || (Array.isArray(base.columns) && base.columns.indexOf(col.name) !== -1);
      var sort = base.sorts.filter(function (item) { return item.property === col.name; })[0] || null;
      var sortOrder = sort ? base.sorts.indexOf(sort) + 1 : 0;
      var th = h('th', { class: enabled ? '' : 'col-off' });
      var thWrap = h('div', { class: 'th-wrap' });
      var sortBadge = null;
      if (sort) {
        sortBadge = h('span', { class: 'th-sort', text: (sortOrder ? String(sortOrder) : '') + (sort.direction === 'ascending' ? ' ▲' : ' ▼') });
      }
      var labelNodes = [h('span', { text: col.name }), sortBadge];
      var button;
      if (meta && col.prop) {
        var isOpen = state.openMenu && state.openMenu.baseId === base.id && state.openMenu.property === col.name;
        button = h('button', {
          type: 'button', class: 'th-btn', 'aria-haspopup': 'dialog', 'aria-expanded': isOpen ? 'true' : 'false',
          title: 'Sort or filter by ' + col.name,
          onclick: function (event) {
            event.stopPropagation();
            if (state.openMenu && state.openMenu.baseId === base.id && state.openMenu.property === col.name) {
              state.openMenu = null;
            } else {
              var rect = event.currentTarget.getBoundingClientRect();
              var menuWidth = 258;
              var menuHeight = 300;
              var left = Math.max(8, Math.min(rect.left, window.innerWidth - menuWidth - 8));
              var top = rect.bottom + 4;
              if (top + menuHeight > window.innerHeight) {
                top = Math.max(8, window.innerHeight - menuHeight - 8);
              }
              state.openMenu = { baseId: base.id, property: col.name, left: left, top: top };
            }
            renderBases();
          }
        }, labelNodes);
        thWrap.appendChild(button);
      } else {
        thWrap.appendChild(h('span', { class: 'th-btn', text: col.name }));
      }
      th.appendChild(thWrap);
      headerRow.appendChild(th);
    });
    thead.appendChild(headerRow);
    table.appendChild(thead);

    var tbody = h('tbody');
    if (state.loadingPreview[base.id] || (previewState && previewState.loading)) {
      tbody.appendChild(h('tr', null, h('td', { class: 'preview-empty', colspan: String(cols.length), text: 'Loading preview from Notion…' })));
    } else if (previewState && previewState.error) {
      tbody.appendChild(h('tr', null, h('td', { class: 'preview-error', colspan: String(cols.length), text: previewState.error })));
    } else if (previewState && previewState.rows && previewState.rows.length) {
      previewState.rows.forEach(function (page) {
        var row = h('tr');
        cols.forEach(function (col) {
          var enabled = col.isTitle || (Array.isArray(base.columns) && base.columns.indexOf(col.name) !== -1);
          var text = buildTableCell(col, page);
          row.appendChild(h('td', { class: enabled ? '' : 'col-off', title: text, text: text || '—' }));
        });
        tbody.appendChild(row);
      });
    } else {
      var limit = clampInt(base.limit, 1, 50, DEFAULT_LIMIT);
      tbody.appendChild(h('tr', null, h('td', {
        class: 'preview-empty', colspan: String(cols.length),
        text: 'No preview loaded yet — click “Load preview” to fetch up to ' + limit + ' row(s) (1 API call).'
      })));
    }
    table.appendChild(tbody);
    card.appendChild(h('div', { class: 'table-wrap' }, table));

    return card;
  }

  function removeOpenMenuLayer() {
    var existing = document.querySelector('.col-menu');
    if (existing && existing.parentNode) existing.parentNode.removeChild(existing);
  }

  function renderOpenMenuLayer() {
    if (!state.openMenu) return;
    var base = findBase(state.openMenu.baseId);
    var meta = base ? findMeta(base.id) : null;
    if (!base || !meta) { state.openMenu = null; return; }
    var prop = meta.properties.filter(function (item) { return item.name === state.openMenu.property; })[0];
    if (!prop) { state.openMenu = null; return; }
    var menu = buildColumnMenu(base, meta, prop, null);
    menu.style.left = state.openMenu.left + 'px';
    menu.style.top = state.openMenu.top + 'px';
    document.body.appendChild(menu);
  }

  function renderBases() {
    var container = $('bases');
    var empty = $('bases-empty');
    if (!container) return;
    removeOpenMenuLayer();
    container.innerHTML = '';
    if (empty) empty.classList.toggle('hidden', state.config.bases.length > 0);
    state.config.bases.forEach(function (base) {
      container.appendChild(renderBaseCard(base));
    });
    renderOpenMenuLayer();
  }

  function renderAll() {
    renderCounts();
    renderDbList();
    renderBases();
    updateTokenUi();
    updateActionButtons();
    updateDirtyUi();
    updateSaveButton();
  }

  async function loadPreview(base) {
    if (state.loadingPreview[base.id]) return;
    var meta = findMeta(base.id);
    if (!state.token) {
      state.preview[base.id] = { rows: [], error: 'Save a Notion token first to load a preview.', loading: false };
      renderBases();
      return;
    }
    if (!meta) {
      state.preview[base.id] = { rows: [], error: 'Property metadata is unavailable — click “Load databases” first.', loading: false };
      renderBases();
      return;
    }
    state.loadingPreview[base.id] = true;
    state.preview[base.id] = { rows: [], error: null, loading: true };
    renderBases();
    try {
      var limit = clampInt(base.limit, 1, 50, DEFAULT_LIMIT);
      var titlePropName = titlePropertyName(base, meta);
      var body = { page_size: limit };
      var sorts = [];
      base.sorts.forEach(function (sort) {
        if (!meta.properties.some(function (prop) { return prop.name === sort.property; })) return;
        sorts.push({ property: sort.property, direction: sort.direction === 'descending' ? 'descending' : 'ascending' });
      });
      if (sorts.length) body.sorts = sorts;
      var filters = [];
      base.filters.forEach(function (filter) {
        var prop = meta.properties.filter(function (item) { return item.name === filter.property; })[0];
        if (!prop) throw new Error('Filter property "' + filter.property + '" is not in the database schema. Remove the filter badge.');
        filters.push(buildNotionFilter(prop, filter.value));
      });
      if (filters.length === 1) body.filter = filters[0];
      else if (filters.length > 1) body.filter = { and: filters };

      var filterProperties = [];
      function addFilterProperty(name) {
        if (name && filterProperties.indexOf(name) === -1) filterProperties.push(name);
      }
      addFilterProperty(titlePropName);
      if (Array.isArray(base.columns)) {
        base.columns.forEach(function (name) {
          if (meta.properties.some(function (prop) { return prop.name === name; })) addFilterProperty(name);
        });
      }
      if (!Array.isArray(base.columns)) {
        meta.properties.forEach(function (prop) {
          if (prop.type !== 'title' && prop.name !== titlePropName) addFilterProperty(prop.name);
        });
      }
      base.sorts.forEach(function (sort) { addFilterProperty(sort.property); });
      base.filters.forEach(function (filter) { addFilterProperty(filter.property); });
      var query = filterProperties.map(function (name) { return 'filter_properties=' + encodeURIComponent(name); }).join('&');
      var path = '/data_sources/' + encodeURIComponent(base.id) + '/query' + (query ? '?' + query : '');
      var response = await notionRequest('POST', path, body);
      var data = response.body;
      var results = data && Array.isArray(data.results) ? data.results : [];
      var rows = results.filter(function (row) { return !row || !row.object || row.object === 'page'; });
      state.preview[base.id] = { rows: rows, error: null, loading: false };
      log('info', 'Loaded preview for base ' + base.id + ' (' + rows.length + ' rows)');
    } catch (err) {
      state.preview[base.id] = { rows: [], error: (err && err.message) || String(err), loading: false };
      log('warn', 'Preview load failed for base ' + base.id + ': ' + ((err && err.code) || 'error'));
    } finally {
      delete state.loadingPreview[base.id];
      renderBases();
    }
  }

  async function loadDiscovery() {
    if (state.discoveryLoading) return;
    if (!state.token) {
      setNotice($('discovery-status'), 'Save a Notion token first to load databases.', 'warn');
      return;
    }
    state.discoveryLoading = true;
    updateActionButtons();
    setNotice($('discovery-status'), 'Loading databases from Notion…', 'info');
    var byId = {};
    var pages = 0;
    var truncated = false;
    try {
      var cursor = null;
      do {
        var body = { filter: { property: 'object', value: 'data_source' }, page_size: 100 };
        if (cursor) body.start_cursor = cursor;
        var response = await notionRequest('POST', '/search', body);
        var data = response.body;
        if (!data || !Array.isArray(data.results)) {
          throw new NotionError('Unexpected Notion search response (missing results array).', 'parse');
        }
        data.results.forEach(function (item) { collectDiscovered(item, byId); });
        pages += 1;
        var nextCursor = data.has_more && typeof data.next_cursor === 'string' && data.next_cursor ? data.next_cursor : null;
        if (nextCursor && nextCursor === cursor) nextCursor = null;
        if (nextCursor && pages >= MAX_PAGES) {
          truncated = true;
          nextCursor = null;
        }
        cursor = nextCursor;
      } while (cursor);

      var entries = Object.keys(byId).map(function (id) { return byId[id]; });
      entries.sort(function (left, right) {
        var a = (left.title || '').trim().toLowerCase();
        var b = (right.title || '').trim().toLowerCase();
        if (a < b) return -1;
        if (a > b) return 1;
        if (left.id < right.id) return -1;
        if (left.id > right.id) return 1;
        return 0;
      });
      state.discovered = entries;
      state.discoveryLoaded = true;
      var changed = false;
      state.config.bases.forEach(function (base) {
        if (ensureBaseDefaults(base)) changed = true;
      });
      if (changed) markDirty();
      if (entries.length) {
        setNotice($('discovery-status'), 'Loaded ' + entries.length + ' database' + (entries.length === 1 ? '' : 's') +
          (truncated ? ' (first ' + MAX_PAGES + ' pages)' : '') + '. Tick the ones to show in the OSD.', 'ok');
      } else {
        setNotice($('discovery-status'), 'No databases found. Share a database with your connection in Notion (••• → Connections), then click Load databases again.', 'warn');
      }
      log('info', 'Discovery loaded ' + entries.length + ' databases');
    } catch (err) {
      setNotice($('discovery-status'), (err && err.message) || String(err), 'crit');
      log('warn', 'Discovery failed: ' + ((err && err.code) || 'error'));
    } finally {
      state.discoveryLoading = false;
      renderAll();
    }
  }

  async function saveToken() {
    var input = $('token-input');
    var value = input && input.value ? input.value.trim() : '';
    if (!value) {
      setNotice($('token-result'), 'Paste a Notion Integration Token first.', 'warn');
      return;
    }
    if (value.length > 2560) {
      setNotice($('token-result'), 'Token is too long (max 2560 bytes).', 'crit');
      return;
    }
    var button = $('save-token');
    if (button) button.disabled = true;
    try {
      var result = await bridge.secret.set(TOKEN_NAME, value);
      if (!result || result.stored !== true) throw new Error('Secret was not stored.');
      state.token = value;
      if (input) input.value = '';
      updateTokenUi();
      setNotice($('token-result'), 'Token saved (Credential Manager). The OSD refresh is triggered automatically.', 'ok');
      log('info', 'Notion token updated via settings page');
      renderAll();
      loadDiscovery();
    } catch (err) {
      setNotice($('token-result'), 'Could not save token: ' + ((err && err.message) || String(err)), 'crit');
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function clearToken() {
    var button = $('clear-token');
    if (button) button.disabled = true;
    try {
      var result = await bridge.secret.delete(TOKEN_NAME);
      if (!result || result.deleted !== true) throw new Error('Secret delete did not confirm.');
      state.token = null;
      updateTokenUi();
      setNotice($('token-result'), 'Token cleared. The OSD shows a configuration error until a token is configured.', 'warn');
      log('info', 'Notion token cleared via settings page');
      renderAll();
    } catch (err) {
      setNotice($('token-result'), 'Could not clear token: ' + ((err && err.message) || String(err)), 'crit');
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function testToken() {
    var input = $('token-input');
    var candidate = input && input.value ? input.value.trim() : '';
    var tokenToTest = candidate || state.token;
    if (!tokenToTest) {
      setNotice($('token-result'), 'Enter or save a Notion token first.', 'warn');
      return;
    }
    var button = $('test-token');
    if (button) button.disabled = true;
    setNotice($('token-result'), 'Testing token against GET /v1/users/me…', 'info');
    try {
      var response = await notionRequest('GET', '/users/me', null, tokenToTest);
      var body = response.body || {};
      var workspace = body.bot && body.bot.workspace_name ? body.bot.workspace_name : '';
      var who = body.name || workspace || body.id || 'Notion user';
      var label = workspace && body.name ? body.name + ' — ' + workspace : who;
      setNotice($('token-result'), 'Token works. Connected as ' + label + ' (HTTP ' + response.status + ').', 'ok');
      log('info', 'Token test succeeded (HTTP ' + response.status + ')');
    } catch (err) {
      setNotice($('token-result'), 'Token test failed: ' + ((err && err.message) || String(err)), 'crit');
      log('warn', 'Token test failed: ' + ((err && err.code) || 'error'));
    } finally {
      if (button) button.disabled = false;
    }
  }

  function buildConfigForSave() {
    var basesOut = state.config.bases.map(function (base) {
      var meta = findMeta(base.id);
      var columns = Array.isArray(base.columns) ? base.columns.slice() : [];
      if (meta) {
        var titlePropName = titlePropertyName(base, meta);
        var ordered = [];
        meta.properties.forEach(function (prop) {
          if (prop.name !== titlePropName && columns.indexOf(prop.name) !== -1) ordered.push(prop.name);
        });
        columns.forEach(function (name) {
          if (name !== titlePropName && ordered.indexOf(name) === -1) ordered.push(name);
        });
        columns = ordered;
      }
      var sorts = [];
      var seenSorts = {};
      base.sorts.forEach(function (sort) {
        if (sorts.length >= MAX_SORTS || seenSorts[sort.property]) return;
        if (meta && !meta.properties.some(function (prop) { return prop.name === sort.property; })) return;
        seenSorts[sort.property] = true;
        sorts.push({ property: sort.property, direction: sort.direction === 'descending' ? 'descending' : 'ascending' });
      });
      var filters = base.filters.map(function (filter) {
        return { property: filter.property, value: filter.value };
      });
      return {
        id: base.id,
        title: (meta && meta.title) || base.title || '',
        title_property: base.title_property || '',
        columns: columns,
        sorts: sorts,
        filters: filters,
        section_title: String(base.section_title || '').trim(),
        limit: clampInt(base.limit, 1, 50, DEFAULT_LIMIT),
        refresh_seconds: clampInt(base.refresh_seconds, 10, 300, DEFAULT_REFRESH)
      };
    });
    return { version: 1, bases: basesOut };
  }

  async function saveConfig() {
    if (state.saving || !state.ready) return;
    var configToSave = buildConfigForSave();
    var payload = {};
    payload[CONFIG_KEY] = configToSave;
    var jsonText = JSON.stringify(payload);
    if (jsonText.length > 16 * 1024) {
      setSaveStatus('Save failed: configuration is larger than the 16 KiB settings limit. Remove bases/columns or shorten names.', 'crit');
      return;
    }
    state.saving = true;
    updateSaveButton();
    setSaveStatus('Saving configuration…', '');
    try {
      var result = await bridge.settings.set(payload);
      if (!result || result.ok !== true) {
        throw new Error((result && result.error) || 'settings.set failed');
      }
      state.config = normalizeLoadedConfig(configToSave);
      state.dirty = false;
      updateDirtyUi();
      setSaveStatus('Saved — the OSD will refresh with the new settings now.', 'ok');
      log('info', 'Saved Notion settings (' + configToSave.bases.length + ' base(s))');
      renderAll();
    } catch (err) {
      setSaveStatus('Save failed: ' + ((err && err.message) || String(err)), 'crit');
      log('warn', 'Settings save failed: ' + ((err && err.code) || err));
    } finally {
      state.saving = false;
      updateSaveButton();
    }
  }

  async function openExternal(url) {
    if (!bridge || typeof bridge.openExternal !== 'function') {
      setNotice($('token-result'), 'Host does not expose open_external. URL: ' + url, 'warn');
      return;
    }
    try {
      await bridge.openExternal(url);
    } catch (err) {
      setNotice($('token-result'), 'Could not open link: ' + ((err && err.message) || String(err)), 'warn');
    }
  }

  function bindEvents() {
    $('save-token').addEventListener('click', saveToken);
    $('clear-token').addEventListener('click', clearToken);
    $('test-token').addEventListener('click', testToken);
    $('token-input').addEventListener('keydown', function (event) {
      if (event.key === 'Enter') { event.preventDefault(); testToken(); }
    });
    $('load-databases').addEventListener('click', loadDiscovery);
    $('db-filter').addEventListener('input', renderDbList);
    $('save-config').addEventListener('click', saveConfig);
    $('close-settings').addEventListener('click', function () {
      try { window.close(); } catch (err) { /* ignore */ }
    });
    $('open-connections').addEventListener('click', function () {
      openExternal(DEVELOPER_CONNECTIONS_URL);
    });
    document.addEventListener('click', function (event) {
      if (!state.openMenu) return;
      var target = event.target;
      if (target && target.closest && (target.closest('.col-menu') || target.closest('.th-btn'))) return;
      state.openMenu = null;
      renderBases();
    });
    document.addEventListener('keydown', function (event) {
      if (event.key === 'Escape' && state.openMenu) {
        state.openMenu = null;
        renderBases();
      }
    });
  }

  async function init() {
    if (!bridge) {
      showBridgeError('window.devosd is unavailable. Open this page from DevOsd → Plugins → Notion → Open settings.');
      return;
    }
    bindEvents();
    setSaveStatus('Loading saved settings…', '');
    try {
      if (bridge.info) {
        bridge.info().then(function (info) {
          if (info && info.version) {
            var title = document.querySelector('.topbar h1 .muted');
            if (title) title.textContent = 'settings · v' + info.version;
          }
        }).catch(function () { /* optional */ });
      }
      var results = await Promise.all([
        bridge.secret.get(TOKEN_NAME),
        bridge.settings.get()
      ]);
      var secretResult = results[0];
      var settingsResult = results[1];
      state.token = secretResult && typeof secretResult.value === 'string' && secretResult.value.trim() ? secretResult.value : null;
      var stored = settingsResult && settingsResult.settings ? settingsResult.settings[CONFIG_KEY] : undefined;
      state.config = normalizeLoadedConfig(stored);
      state.ready = true;
      state.dirty = false;
      updateTokenUi();
      updateDirtyUi();
      setSaveStatus(state.config.bases.length ? 'Loaded ' + state.config.bases.length + ' selected database(s).' : 'No saved configuration yet.', 'muted');
      renderAll();
      if (state.token) {
        loadDiscovery();
      } else {
        setNotice($('discovery-status'), 'Save a Notion token, then click Load databases.', 'warn');
      }
    } catch (err) {
      state.ready = true;
      showBridgeError('Failed to load settings: ' + ((err && err.message) || String(err)));
      setSaveStatus('Failed to load settings.', 'crit');
      updateSaveButton();
    }
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
