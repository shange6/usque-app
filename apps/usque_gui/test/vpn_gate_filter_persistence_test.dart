import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:usque/models/app_models.dart';
import 'package:usque/screens/chain_proxy_screen.dart';
import 'package:usque/state/app_controller.dart';

import 'ui_workflow_test.dart' show workflowHost;
import 'vpngate_test.dart' show GateEngine, server;

/// Hosts the chain page (which mounts the VPN Gate editor) with the given
/// persisted preferences, mirroring a fresh app start.
Future<AppController> hostWithPreferences(
  WidgetTester tester,
  GateEngine engine,
  Map<String, Object> preferences,
) async {
  SharedPreferences.setMockInitialValues(preferences);
  tester.view.devicePixelRatio = 1;
  tester.view.physicalSize = const Size(980, 1000);
  addTearDown(tester.view.resetDevicePixelRatio);
  addTearDown(tester.view.resetPhysicalSize);
  engine.legacyProfilesImported = true;
  engine.storedProfiles[0] = engine.storedProfiles[0].copyWith(
    chainExit: const ChainExitSettings(source: ChainSource.vpnGate),
  );
  final app = AppController(engine);
  await app.initialize();
  app.localePreference = LocalePreference.english;
  addTearDown(app.dispose);
  await tester.pumpWidget(
    workflowHost(app, home: ChainProxyScreen(controller: app)),
  );
  await tester.pumpAndSettle();
  return app;
}

void main() {
  testWidgets('persisted country and sort seed the first directory query', (
    tester,
  ) async {
    final engine = GateEngine();
    final app = await hostWithPreferences(tester, engine, {
      'vpn_gate_country': 'JP',
      'vpn_gate_sort': 'score',
      'vpn_gate_favorites_only': false,
    });
    expect(app.vpnGateCountry, 'JP');
    expect(app.vpnGateSort, VpnGateSort.score);
    expect(app.vpnGateFavoritesOnly, isFalse);
    // The very first query already uses the restored filters; there is no
    // all-countries/status pass before it.
    expect(engine.country, 'JP');
    expect(engine.sorts, isNotEmpty);
    expect(engine.sorts.toSet(), {VpnGateSort.score});
    expect(find.byKey(const ValueKey('vpn-gate-sort-score')), findsOneWidget);
    expect(find.byKey(const ValueKey('vpn-gate-country-JP')), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('changing country and sort writes through immediately', (
    tester,
  ) async {
    final engine = GateEngine();
    final app = await hostWithPreferences(tester, engine, {});
    final sortField = find.byKey(const ValueKey('vpn-gate-sort-status'));
    await tester.ensureVisible(sortField);
    await tester.tap(sortField);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Rating').last);
    await tester.pumpAndSettle();
    final country = find.byType(DropdownButtonFormField<String>);
    await tester.ensureVisible(country);
    await tester.tap(country);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Japan (1)').last);
    await tester.pumpAndSettle();

    final preferences = await SharedPreferences.getInstance();
    expect(preferences.getString('vpn_gate_sort'), 'score');
    expect(preferences.getString('vpn_gate_country'), 'JP');
    expect(app.vpnGateSort, VpnGateSort.score);
    expect(app.vpnGateCountry, 'JP');

    // A fresh controller over the same stored values (an app restart)
    // restores the choices without the editor ever being opened.
    final restarted = AppController(
      GateEngine()..legacyProfilesImported = true,
    );
    addTearDown(restarted.dispose);
    await restarted.initialize();
    expect(restarted.vpnGateCountry, 'JP');
    expect(restarted.vpnGateSort, VpnGateSort.score);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('favorites scope keeps country, sort and the pool list', (
    tester,
  ) async {
    final engine = GateEngine();
    final app = await hostWithPreferences(tester, engine, {
      'vpn_gate_country': 'JP',
      'vpn_gate_sort': 'latency',
    });
    final favorites = find.byKey(const ValueKey('vpn-gate-favorites'));
    await tester.ensureVisible(favorites);
    await tester.tap(favorites);
    await tester.pumpAndSettle();

    final preferences = await SharedPreferences.getInstance();
    expect(preferences.getBool('vpn_gate_favorites_only'), isTrue);
    expect(preferences.getString('vpn_gate_country'), 'JP');
    expect(preferences.getString('vpn_gate_sort'), 'latency');
    expect(find.byKey(const ValueKey('vpn-gate-country-JP')), findsOneWidget);
    expect(engine.country, 'JP');

    // Switching back to the full pool restores the same filters and list
    // instead of resetting the country to all regions.
    final pool = find.byKey(const ValueKey('vpn-gate-pool'));
    await tester.ensureVisible(pool);
    await tester.tap(pool);
    await tester.pumpAndSettle();
    expect(app.vpnGateFavoritesOnly, isFalse);
    expect(app.vpnGateCountry, 'JP');
    expect(app.vpnGateSort, VpnGateSort.latency);
    expect(find.byKey(const ValueKey('vpn-gate-country-JP')), findsOneWidget);
    expect(find.byKey(const ValueKey('vpn-gate-sort-latency')), findsOneWidget);
    expect(engine.country, 'JP');
    expect(engine.sorts.last, VpnGateSort.latency);
    expect(
      find.byKey(ValueKey('vpn-gate-node-${server.id}')),
      findsOneWidget,
    );
    await tester.pumpWidget(const SizedBox());

    // Restarting lands back in the pool scope with the same filters.
    final restartedEngine = GateEngine();
    final restarted = await hostWithPreferences(tester, restartedEngine, {
      'vpn_gate_country': 'JP',
      'vpn_gate_sort': 'latency',
      'vpn_gate_favorites_only': false,
    });
    expect(restarted.vpnGateFavoritesOnly, isFalse);
    expect(restarted.vpnGateCountry, 'JP');
    expect(find.byKey(const ValueKey('vpn-gate-sort-latency')), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('persisted local probe target seeds the selector', (tester) async {
    final app = await hostWithPreferences(tester, GateEngine(), {
      'vpn_gate_local_probe_target': 80,
    });
    expect(app.vpnGateLocalProbeTarget, 80);
    final dropdown = find.descendant(
      of: find.byKey(const ValueKey('vpn-gate-local-probe-target-field')),
      matching: find.byType(DropdownButtonFormField<int>),
    );
    expect(
      tester.widget<DropdownButtonFormField<int>>(dropdown).initialValue,
      80,
    );
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('malformed persisted local probe target falls back to 30', (
    tester,
  ) async {
    final app = await hostWithPreferences(tester, GateEngine(), {
      'vpn_gate_local_probe_target': 37,
    });
    expect(app.vpnGateLocalProbeTarget, 30);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('malformed persisted filters fall back instead of breaking', (
    tester,
  ) async {
    final engine = GateEngine();
    final app = await hostWithPreferences(tester, engine, {
      'vpn_gate_country': 'not-a-country!',
      'vpn_gate_sort': 'bogus',
    });
    expect(app.vpnGateCountry, 'ALL');
    expect(app.vpnGateSort, VpnGateSort.status);
    expect(engine.country, isNull);
    expect(engine.sorts.toSet(), {VpnGateSort.status});
    expect(tester.takeException(), isNull);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets(
    'a persisted country missing from the directory stays selectable',
    (tester) async {
      final engine = GateEngine();
      await hostWithPreferences(tester, engine, {'vpn_gate_country': 'ZZ'});
      expect(engine.country, 'ZZ');
      expect(find.byKey(const ValueKey('vpn-gate-country-ZZ')), findsOneWidget);
      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox());
    },
  );

  testWidgets(
    're-entering the editor shows the previous list while it reloads',
    (tester) async {
      final engine = GateEngine();
      final app = await hostWithPreferences(tester, engine, {
        'vpn_gate_country': 'JP',
        'vpn_gate_sort': 'score',
      });
      expect(
        find.byKey(ValueKey('vpn-gate-node-${server.id}')),
        findsOneWidget,
      );
      // Leave the page, then come back with the next query held open: the
      // seeded page must be visible before the query returns.
      await tester.pumpWidget(const SizedBox());
      engine.pending = Completer<VpnGateDirectory>();
      await tester.pumpWidget(
        workflowHost(app, home: ChainProxyScreen(controller: app)),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 100));
      expect(
        find.byKey(ValueKey('vpn-gate-node-${server.id}')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('vpn-gate-country-JP')), findsOneWidget);
      await tester.pumpWidget(const SizedBox());
    },
  );
}
