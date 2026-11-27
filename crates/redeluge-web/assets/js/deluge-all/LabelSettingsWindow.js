/**
 * Deluge.LabelSettingsWindow.js
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 *
 * What a label does to the torrents in it.
 *
 * These options used to sit under the list in Preferences, filled in when you
 * selected a row, which made the list a control rather than a list: selecting
 * a label to read what it applied also armed an Apply that would write it
 * back, and the form under the grid belonged to whichever row had been touched
 * last. A window belongs to one label, says so in its title, and is closed by
 * Cancel.
 *
 * It is reached from the two places a label is: its row in the sidebar, and
 * its row in Preferences. The tracker rules window is the same shape for the
 * same reason, so the two behave alike.
 *
 * Everything here goes through `label.set_options`, which merges what it is
 * sent over what is stored, so this window sends its own fields and nothing
 * else — an option a future version adds is not dropped by opening this one
 * and pressing OK.
 */
Ext.ns('Deluge');

/**
 * @class Deluge.LabelSettingsWindow
 * @extends Deluge.SectionedWindow
 */
Deluge.LabelSettingsWindow = Ext.extend(Deluge.SectionedWindow, {
    title: _('Label Settings'),

    initComponent: function () {
        Deluge.LabelSettingsWindow.superclass.initComponent.call(this);

        // Whoever opened this window may be showing the same options in a
        // list, so it says when it has written something.
        this.addEvents('saved');

        this.addButton(_('Cancel'), this.onCancel, this);
        this.addButton(_('OK'), this.onOk, this);

        this.fields = {};

        // A box per group rather than three switches in one column. Which four
        // fields a switch governs was a matter of counting indents before, and
        // the window is mostly fields.
        var bandwidth = this.group(
            'apply_max',
            _('Bandwidth limits'),
            _('Bandwidth')
        );
        this.fields.max_download_speed = bandwidth.add(
            this.spinner(_('Maximum download (KiB/s):'), 1)
        );
        this.fields.max_upload_speed = bandwidth.add(
            this.spinner(_('Maximum upload (KiB/s):'), 1)
        );
        this.fields.max_connections = bandwidth.add(
            this.spinner(_('Maximum connections:'), 0)
        );
        this.fields.max_upload_slots = bandwidth.add(
            this.spinner(_('Maximum upload slots:'), 0)
        );
        this.fields.prioritize_first_last = bandwidth.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Download the first and last pieces first'),
        });

        var seeding = this.group('apply_queue', _('Seeding rules'), _('Seeding'));
        this.fields.is_auto_managed = seeding.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Let the queue manage these torrents'),
        });
        this.fields.stop_at_ratio = seeding.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Stop seeding at ratio'),
        });
        this.fields.stop_ratio = seeding.add(this.spinner(_('Ratio:'), 1, 0.1));
        this.fields.remove_at_ratio = seeding.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Remove the torrent at that ratio'),
        });

        var move = this.group(
            'apply_move_completed',
            _('Move on completion'),
            _('Move')
        );
        this.fields.move_completed_path = move.add({
            xtype: 'textfield',
            fieldLabel: _('Move to:'),
            labelSeparator: '',
            width: 220,
        });

        var stuck = this.group(
            'apply_stuck',
            _('Downloads that never start'),
            _('Stalled')
        );
        this.fields.stuck_hours = stuck.add({
            xtype: 'durationfield',
            fieldLabel: _('Nothing arriving for:'),
            width: 220,
        });
        this.fields.stuck_max_progress = stuck.add(
            this.spinner(_('And no further along than (%):'), 0, 1, 0)
        );
        stuck.add({
            xtype: 'label',
            text: _(
                'Zero per cent takes only what never started, which is the default. Raising it puts torrents that did start and then stalled in scope. The hours are counted in time spent trying, so a torrent that sat in the queue or was paused overnight has not been failing for a night.'
            ),
            style: 'display: block; margin: 2px 0 6px 0; opacity: 0.72;',
        });
        this.fields.stuck_dead_only = stuck.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Only when the tracker says nobody has it (Dead)'),
        });
        this.fields.stuck_action = stuck.add({
            xtype: 'combo',
            fieldLabel: _('Then:'),
            labelSeparator: '',
            width: 220,
            mode: 'local',
            triggerAction: 'all',
            editable: false,
            valueField: 'id',
            displayField: 'text',
            value: 'pause',
            store: new Ext.data.ArrayStore({
                idIndex: 0,
                fields: ['id', 'text'],
                data: [
                    ['pause', _('Pause it and leave it alone')],
                    ['remove', _('Remove it')],
                ],
            }),
            listeners: { select: this.onSwitched, scope: this },
        });
        this.fields.stuck_label = stuck.add({
            xtype: 'textfield',
            fieldLabel: _('Put it in label:'),
            labelSeparator: '',
            width: 160,
            emptyText: _('leave its label alone'),
        });
        this.fields.stuck_remove_data = stuck.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Delete their files as well'),
            handler: this.onSwitched,
            scope: this,
        });
        // Shown only while it is ticked: a warning that is always there is one
        // nobody reads by the third time they open this window.
        this.stuckWarning = stuck.add({
            xtype: 'label',
            hidden: true,
            text: _(
                'The files will be deleted from disk. There is no undo, and nothing else is asked first. A torrent at 0% has downloaded nothing, so this is usually an empty directory.'
            ),
            style: 'display: block; margin: 2px 0 0 18px; color: #e6381f;',
        });

        var archive = this.group(
            'apply_archive',
            _('Archive quiet torrents'),
            _('Archive')
        );
        // A list, not free text: a target that does not exist would leave
        // the rule silently doing nothing. Filled from Preferences, Archive
        // each time the window opens.
        this.archiveTargets = new Ext.data.ArrayStore({
            fields: ['name'],
            data: [],
        });
        this.fields.archive_target = archive.add({
            xtype: 'combo',
            fieldLabel: _('To target:'),
            labelSeparator: '',
            width: 160,
            mode: 'local',
            triggerAction: 'all',
            editable: false,
            store: this.archiveTargets,
            valueField: 'name',
            displayField: 'name',
            emptyText: _('choose a target'),
        });
        this.fields.archive_after_hours = archive.add({
            xtype: 'durationfield',
            fieldLabel: _('After idle for:'),
            width: 220,
        });
        archive.add({
            xtype: 'label',
            text: _(
                'A finished torrent that has sent and received nothing for this long is moved to the archive and keeps seeding from there. Zero moves it as soon as it finishes. The other rules still apply: removing with files deletes them from the archive.'
            ),
            style: 'display: block; margin: 2px 0 6px 0; opacity: 0.72;',
        });
        // Not under the switch above: it is for when this label does not
        // archive, which is exactly when that switch is off.
        this.fields.restore_local = archive.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Bring archived torrents back to local disk'),
        });
        archive.add({
            xtype: 'label',
            text: _(
                'When Archive is off for this label, its torrents that are on an archive are moved back to its completed folder (or the download folder), one at a time and only if there is room. Off, they stay on the archive and keep seeding from there.'
            ),
            style: 'display: block; margin: 2px 0 6px 0; opacity: 0.72;',
        });

        // The tracker rules' three removals, for a label. No switch over the
        // box: each line is its own switch, as in the tracker window.
        var removal = this.addSection(_('Auto remove')).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            title: _('Remove automatically'),
            autoHeight: true,
            labelWidth: 170,
        });
        var line = function (name, caption) {
            this.fields[name] = removal.add({
                xtype: 'checkbox',
                hideLabel: true,
                boxLabel: caption,
                handler: this.onSwitched,
                scope: this,
            });
        };
        var hours = function (name, caption) {
            this.fields[name] = removal.add({
                xtype: 'durationfield',
                fieldLabel: caption,
                width: 220,
            });
        };
        line.call(this, 'auto_remove', _('Finished torrents, after a while'));
        hours.call(this, 'remove_after_hours', _('Wait this long:'));
        line.call(this, 'remove_data', _('Delete their files as well'));
        line.call(this, 'remove_when_down', _('Downloads whose tracker is down'));
        hours.call(this, 'remove_down_hours', _('Down for:'));
        line.call(this, 'remove_down_data', _('Delete the partial files as well'));
        line.call(this, 'remove_when_inactive', _('Torrents that stopped transferring'));
        hours.call(this, 'inactive_hours', _('Inactive for:'));
        line.call(this, 'inactive_low_availability', _('Only when nobody has a full copy'));
        line.call(this, 'inactive_remove_data', _('Delete their files as well'));
        hours.call(this, 'min_seed_hours', _('Never before seeding:'));
        removal.add({
            xtype: 'label',
            text: _(
                'The same rules as a tracker’s, for this label. A tracker’s own rule is asked first. “Never before seeding” protects finished torrents from every automatic removal until they have seeded that long, tracker rules included. Never remove, below, turns all of this off.'
            ),
            style: 'display: block; margin: 2px 0 0 0; opacity: 0.72;',
        });

        var seedTime = this.group(
            'apply_seed_time',
            _('Stop seeding after a while'),
            _('Seed time')
        );
        this.fields.seed_hours = seedTime.add({
            xtype: 'durationfield',
            fieldLabel: _('Seeded for:'),
            width: 220,
        });
        this.fields.seed_action = seedTime.add({
            xtype: 'combo',
            fieldLabel: _('Then:'),
            labelSeparator: '',
            width: 220,
            mode: 'local',
            triggerAction: 'all',
            editable: false,
            valueField: 'id',
            displayField: 'text',
            value: 'pause',
            store: new Ext.data.ArrayStore({
                idIndex: 0,
                fields: ['id', 'text'],
                data: [
                    ['pause', _('Pause it')],
                    ['remove', _('Remove it')],
                ],
            }),
            listeners: { select: this.onSwitched, scope: this },
        });
        this.fields.seed_remove_data = seedTime.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Delete its files as well'),
        });
        seedTime.add({
            xtype: 'label',
            text: _(
                'Counted in time spent seeding, which does not run while a torrent is paused.'
            ),
            style: 'display: block; margin: 2px 0 6px 0; opacity: 0.72;',
        });

        var exempt = this.addSection(_('Exemptions')).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            title: _('Left alone by'),
            autoHeight: true,
            labelWidth: 170,
        });
        this.fields.exempt_idle_pause = exempt.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Pause Idle Downloads'),
        });
        this.fields.exempt_disk_space = exempt.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Free Space (the disk can then fill up)'),
        });

        var auto = this.addSection(_('Auto label')).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            title: _('Put new torrents in this label'),
            autoHeight: true,
            labelWidth: 170,
        });
        this.fields.auto_add = auto.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('When they announce to one of these trackers'),
            handler: this.onSwitched,
            scope: this,
        });
        this.fields.auto_add_trackers = auto.add({
            xtype: 'textarea',
            hideLabel: true,
            width: 300,
            height: 70,
            emptyText: _('one tracker per line, e.g. tracker.example.org'),
        });

        // Not a group either: it governs nothing, it refuses. A switch with
        // fields under it would suggest there is something to configure, and
        // there is not — the whole setting is the one line.
        var keep = this.addSection(_('Removal')).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            title: _('Removal'),
            autoHeight: true,
            labelWidth: 170,
        });
        this.fields.never_remove = keep.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Never remove these torrents automatically'),
        });
        keep.add({
            xtype: 'label',
            text: _(
                'The label wins over a tracker rule. A tracker rule is the terms of a whole domain — "remove finished torrents after a week" — and this is you naming the exceptions, so when the two disagree nothing is removed. It covers the tracker rule and the rule for downloads that never start, which pauses them instead, and it turns this label’s own Remove at ratio off. It does not cover pressing Remove: that is you saying so about one torrent, now.'
            ),
            style: 'display: block; margin: 2px 0 0 0; opacity: 0.72;',
        });

        // The last box is not a group: it has no switch, because it is the
        // one option here that does nothing to the torrents. It decides what
        // the list shows, so it says so in a legend rather than in a switch.
        var view = this.addSection(_('Torrent list')).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            title: _('In the torrent list'),
            autoHeight: true,
            labelWidth: 170,
        });
        this.fields.hide_by_default = view.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: _('Hide these torrents unless asked for'),
        });
        view.add({
            xtype: 'label',
            text: _(
                'They are still there: pick the label in the sidebar to see them, or tick it under Show labels in the Label column’s header menu.'
            ),
            style: 'display: block; margin: 2px 0 0 0; opacity: 0.72;',
        });

        // The *arr that uses this label as its category. Not label options:
        // the key is a secret, so it is stored apart and never read back
        // (`redeluge.get_arr` only says whether there is one).
        var arr = this.addSection(_('*arr software')).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            title: _('*arr software'),
            autoHeight: true,
            labelWidth: 170,
        });
        this.arr = {
            url: arr.add({
                xtype: 'textfield',
                fieldLabel: _('Address:'),
                labelSeparator: '',
                width: 220,
                emptyText: 'http://host:port',
            }),
            api_key: arr.add({
                xtype: 'textfield',
                inputType: 'password',
                fieldLabel: _('API key:'),
                labelSeparator: '',
                width: 220,
            }),
            keyNote: arr.add({
                xtype: 'label',
                text: '',
                style: 'display: block; margin: 0 0 4px 175px; opacity: 0.72;',
            }),
            send_blocklist: arr.add({
                xtype: 'checkbox',
                hideLabel: true,
                boxLabel: _('Send banned torrents to its blocklist'),
            }),
            // Up to the user: refusing is the quiet answer, reporting is the
            // one that makes the *arr move on to another release.
            report_returns: arr.add({
                xtype: 'combo',
                fieldLabel: _('Banned, sent again:'),
                labelSeparator: '',
                width: 220,
                mode: 'local',
                triggerAction: 'all',
                editable: false,
                valueField: 'id',
                displayField: 'text',
                value: 'refuse',
                store: new Ext.data.ArrayStore({
                    idIndex: 0,
                    fields: ['id', 'text'],
                    data: [
                        ['refuse', _('Refuse it')],
                        ['report', _('Hold it and report it here')],
                    ],
                }),
            }),
        };
        arr.add({
            xtype: 'button',
            text: _('Test'),
            handler: this.onTestArr,
            scope: this,
        });
        arr.add({
            xtype: 'label',
            text: _(
'A banned torrent of this label is taken out of its queue and put on its blocklist, and it looks for another release. Without the switch, use Send to *arr in Tools, Banned Torrents. A banned torrent sent again is either refused (nothing downloads, but the *arr may try the same release later) or held paused and reported, so this attempt goes on its blocklist too and it moves on, then removed. Saving needs an admin account.'
            ),
            style: 'display: block; margin: 4px 0 0 0; opacity: 0.72;',
        });
    },

    /** What the *arr box asks for. A blank key keeps the stored one. */
    arrOptions: function () {
        return {
            url: this.arr.url.getValue() || '',
            api_key: this.arr.api_key.getValue() || '',
            send_blocklist: this.arr.send_blocklist.getValue() === true,
            report_returns: this.arr.report_returns.getValue() === 'report',
        };
    },

    onTestArr: function () {
        deluge.client.redeluge.test_arr(this.label, this.arrOptions(), {
            success: function (who) {
                Ext.MessageBox.alert(
                    _('*arr software'),
                    Ext.util.Format.htmlEncode(
                        String.format(_('Reached {0}.'), who)
                    )
                );
            },
            failure: function (response) {
                var error = response && response.error;
                Ext.MessageBox.alert(
                    _('*arr software'),
                    Ext.util.Format.htmlEncode(
                        (error && error.message) || _('Could not reach it.')
                    )
                );
            },
            scope: this,
        });
    },

    /**
     * One box: the switch that governs a group, and the fields it governs.
     *
     * The switch is the box's heading rather than a line inside it, which is
     * what the borrowed indent was trying to say. A group whose switch is off
     * is not a group of zeroes, it is a group this label does not touch, and
     * `onSwitched` greys it whole.
     */
    group: function (key, caption, section) {
        var set = this.addSection(section).add({
            xtype: 'fieldset',
            cls: 'x-deluge-option-group',
            autoHeight: true,
            labelWidth: 170,
        });
        this.fields[key] = set.add({
            xtype: 'checkbox',
            hideLabel: true,
            boxLabel: caption,
            ctCls: 'x-deluge-group-switch',
            handler: this.onSwitched,
            scope: this,
        });
        return set;
    },

    /**
     * A number field, since this window needs six of them.
     */
    spinner: function (caption, precision, increment, minValue) {
        return {
            xtype: 'spinnerfield',
            fieldLabel: caption,
            labelSeparator: '',
            width: 80,
            decimalPrecision: precision,
            // -1 for the limits, where it means "no limit". A delay has no
            // such reading, so its floor is passed in as zero.
            minValue: minValue === undefined ? -1 : minValue,
            maxValue: 9999999,
            incrementValue: increment || 1,
        };
    },

    /**
     * Opens the window on one label.
     */
    show: function (name) {
        Deluge.LabelSettingsWindow.superclass.show.call(this);
        this.label = name;
        this.setTitle(String.format(_('Label Settings: {0}'), name));

        // Blank while the options are on their way, rather than the previous
        // label's settings sitting there looking like this one's.
        this.setOptions({});
        this.load();
        this.loadArr();
        this.loadTargets();
    },

    /** The archive targets the target list offers. */
    loadTargets: function () {
        deluge.client.core.get_config_value('archive', {
            success: function (settings) {
                var rows = [];
                Ext.each((settings && settings['targets']) || [], function (t) {
                    if (t && t.name) rows.push([t.name]);
                });
                this.archiveTargets.loadData(rows);
                var field = this.fields.archive_target;
                field.emptyText = rows.length
                    ? _('choose a target')
                    : _('none yet: add one in Preferences, Archive');
                // Redrawn against the list now that it is there.
                field.setValue(field.getValue());
            },
            scope: this,
        });
    },

    loadArr: function () {
        var name = this.label;
        this.arrLoaded = null;
        this.arr.url.setValue('');
        this.arr.api_key.setValue('');
        this.arr.keyNote.setText('');
        this.arr.send_blocklist.setValue(false);
        this.arr.report_returns.setValue('refuse');
        deluge.client.redeluge.get_arr(name, {
            success: function (target) {
                if (!this.isVisible() || this.label !== name) return;
                this.arrLoaded = target;
                this.arr.url.setValue(target['url'] || '');
                this.arr.keyNote.setText(
                    target['has_key']
                        ? _('A key is stored. Leave this blank to keep it.')
                        : ''
                );
                this.arr.send_blocklist.setValue(
                    target['send_blocklist'] === true
                );
                this.arr.report_returns.setValue(
                    target['report_returns'] === true ? 'report' : 'refuse'
                );
            },
            scope: this,
        });
    },

    load: function () {
        var name = this.label;
        deluge.client.label.get_options(name, {
            success: function (options) {
                if (!this.isVisible() || this.label !== name) return;
                this.setOptions(options || {});
            },
            failure: function () {
                // The label may have been removed, or the daemon may be gone.
                // An empty form beats an error dialog over a window somebody
                // just opened.
                if (!this.isVisible() || this.label !== name) return;
                this.setOptions({});
            },
            scope: this,
        });
    },

    setOptions: function (options) {
        for (var name in this.fields) {
            var field = this.fields[name];
            var value = options[name];

            if (field.getXType() === 'checkbox') {
                // Absent means the daemon's default, which is on for a few.
                field.setValue(
                    value === undefined
                        ? Deluge.LabelSettingsWindow.DEFAULTS[name] === true
                        : value === true
                );
            } else if (Deluge.LabelSettingsWindow.isNumber(field.getXType())) {
                field.setValue(Deluge.number(value, this.defaultOf(name)));
            } else if (Ext.isArray(value)) {
                field.setValue(value.join('\n'));
            } else {
                // A stored blank is a real answer for a path or a label, and
                // no answer at all for the action combo. The defaults say
                // which is which rather than every field guessing.
                var fallback = Deluge.LabelSettingsWindow.DEFAULTS[name];
                var text =
                    value === undefined || value === null || value === ''
                        ? fallback
                        : value;
                field.setValue(text === undefined ? '' : text);
            }
        }
        this.onSwitched();
    },

    /**
     * What a number field reads as when the stored options do not have it.
     *
     * The daemon's own default, not a blank and not -1 for everything: an
     * entry written by an older build has only the keys somebody set, and a
     * delay that arrived as -1 would be a rule that fires immediately.
     */
    defaultOf: function (name) {
        var defaults = Deluge.LabelSettingsWindow.DEFAULTS;
        return defaults[name] === undefined ? -1 : defaults[name];
    },

    /**
     * A group's fields mean nothing until its switch is on, so they follow it.
     */
    onSwitched: function () {
        for (var group in Deluge.LabelSettingsWindow.GROUPS) {
            var on = this.fields[group].getValue() === true;
            Ext.each(
                Deluge.LabelSettingsWindow.GROUPS[group],
                function (name) {
                    this.fields[name].setDisabled(!on);
                },
                this
            );
        }

        var lines = {
            auto_remove: ['remove_after_hours', 'remove_data'],
            remove_when_down: ['remove_down_hours', 'remove_down_data'],
            remove_when_inactive: [
                'inactive_hours',
                'inactive_low_availability',
                'inactive_remove_data',
            ],
            auto_add: ['auto_add_trackers'],
        };
        for (var key in lines) {
            var ticked = this.fields[key].getValue() === true;
            Ext.each(
                lines[key],
                function (name) {
                    this.fields[name].setDisabled(!ticked);
                },
                this
            );
        }
        if (this.fields.seed_action) {
            this.fields.seed_remove_data.setDisabled(
                this.fields.apply_seed_time.getValue() !== true ||
                    this.fields.seed_action.getValue() !== 'remove'
            );
        }

        if (this.stuckWarning) {
            var on = this.fields.apply_stuck.getValue() === true;
            var removing = this.fields.stuck_action.getValue() === 'remove';
            // Each of these belongs to one action and means nothing under the
            // other, so the group's own enabling is not the whole story.
            this.fields.stuck_label.setDisabled(!on || removing);
            this.fields.stuck_remove_data.setDisabled(!on || !removing);
            this.stuckWarning.setVisible(
                on && removing && this.fields.stuck_remove_data.getValue() === true
            );
        }
    },

    options: function () {
        var options = {};
        for (var name in this.fields) {
            var field = this.fields[name];
            if (field.getXType() === 'checkbox') {
                options[name] = field.getValue() === true;
            } else if (Deluge.LabelSettingsWindow.isNumber(field.getXType())) {
                // A blank number field reads as NaN and serialises as null,
                // which the daemon has had to defend against once already.
                options[name] = Deluge.number(
                    field.getValue(),
                    this.defaultOf(name)
                );
            } else {
                options[name] = field.getValue() || '';
            }
        }
        // A list in the options, one per line here.
        options['auto_add_trackers'] = (options['auto_add_trackers'] || '')
            .split(/[\n,]+/)
            .map(function (host) {
                return host.trim();
            })
            .filter(function (host) {
                return host.length > 0;
            });
        // The plugin keeps these two together, and the path is meaningless
        // without the switch that turns moving on.
        options['move_completed'] = options['apply_move_completed'];
        return options;
    },

    onCancel: function () {
        this.hide();
    },

    onOk: function () {
        var name = this.label;
        if (!name) {
            this.hide();
            return;
        }
        var options = this.options();

        // The list is showing whatever was decided when it loaded, so turning
        // hiding on or off here has to reach it now. Without this the checkbox
        // appears to do nothing until the next reload.
        if (deluge.torrents && deluge.torrents.setLabelHidden) {
            deluge.torrents.setLabelHidden(
                name,
                options['hide_by_default'] === true
            );
        }

        // Only when something changed: saving it takes an admin account,
        // and a normal one pressing OK on the rest should not be refused.
        var arr = this.arrOptions();
        var before = this.arrLoaded || {};
        if (
            arr.api_key ||
            arr.url !== (before['url'] || '') ||
            arr.send_blocklist !== (before['send_blocklist'] === true) ||
            arr.report_returns !== (before['report_returns'] === true)
        ) {
            deluge.client.redeluge.set_arr(name, arr, {
                failure: function () {
                    Ext.MessageBox.alert(
                        _('*arr software'),
                        _('The daemon did not take the *arr settings.')
                    );
                },
            });
        }

        deluge.client.label.set_options(name, options, {
            success: function () {
                this.fireEvent('saved', this, name);
                if (deluge.ui) deluge.ui.update();
            },
            failure: function () {
                Ext.MessageBox.show({
                    title: _('Label Settings'),
                    msg: _('The daemon did not take the change.'),
                    buttons: Ext.MessageBox.OK,
                    icon: Ext.MessageBox.WARNING,
                    iconCls: 'x-deluge-icon-warning',
                });
            },
            scope: this,
        });
        this.hide();
    },
});

/**
 * The field types this window reads and writes as a number.
 *
 * A delay is entered as days and hours now, but it is still one number in the
 * options, so it goes the same way in and out as a spinner does.
 */
Deluge.LabelSettingsWindow.isNumber = function (xtype) {
    return xtype === 'spinnerfield' || xtype === 'durationfield';
};

/**
 * Which fields each switch governs.
 *
 * The same grouping the daemon applies them in: a switch that is off means the
 * label does not touch those settings at all, so the fields under it are not
 * "zero", they are "not this label's business".
 */
Deluge.LabelSettingsWindow.GROUPS = {
    apply_max: [
        'max_download_speed',
        'max_upload_speed',
        'max_connections',
        'max_upload_slots',
        'prioritize_first_last',
    ],
    apply_queue: [
        'is_auto_managed',
        'stop_at_ratio',
        'stop_ratio',
        'remove_at_ratio',
    ],
    apply_seed_time: ['seed_hours', 'seed_action', 'seed_remove_data'],
    apply_move_completed: ['move_completed_path'],
    apply_stuck: [
        'stuck_hours',
        'stuck_max_progress',
        'stuck_action',
        'stuck_label',
        'stuck_remove_data',
        'stuck_dead_only',
    ],
    apply_archive: ['archive_target', 'archive_after_hours'],
};

/**
 * What a number field reads as when the label's options do not carry it.
 *
 * The daemon's defaults. -1 means "no limit" for the four limits and two is
 * the ratio the plugin has always started at; a delay starts at zero, which
 * means the next sweep rather than never.
 */
Deluge.LabelSettingsWindow.DEFAULTS = {
    max_download_speed: -1,
    max_upload_speed: -1,
    max_connections: -1,
    max_upload_slots: -1,
    stop_ratio: 2,
    stuck_hours: 0,
    archive_after_hours: 0,
    stuck_max_progress: 0,
    // The gentle action, matching the daemon: the one that deletes has to be
    // chosen rather than arrived at.
    stuck_action: 'pause',
    remove_after_hours: 0,
    remove_down_hours: 24,
    inactive_hours: 24,
    min_seed_hours: 0,
    seed_hours: 0,
    seed_action: 'pause',
    // On unless turned off, as in the tracker window.
    remove_down_data: true,
    stuck_remove_data: true,
};

/**
 * The one window, built when something first asks for it.
 *
 * Both doors — the sidebar's menu and the Preferences list — open the same
 * window, so a label's settings cannot be open twice saying two things.
 */
Deluge.LabelSettingsWindow.open = function (name) {
    if (!deluge.labelSettings) {
        deluge.labelSettings = new Deluge.LabelSettingsWindow();
    }
    deluge.labelSettings.show(name);
    return deluge.labelSettings;
};
