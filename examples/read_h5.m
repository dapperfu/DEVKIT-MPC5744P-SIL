% Plot a recording: read_h5('examples/out/record.h5')
function read_h5(file)
    if nargin < 1, file = 'examples/out/record.h5'; end
    t = h5read(file, '/signals/time');
    subplot(2, 1, 1); hold on
    for name = ["D7_red", "D7_green", "D7_blue"]
        stairs(t, double(h5read(file, "/signals/" + name)), 'DisplayName', name);
    end
    legend; hold off
    subplot(2, 1, 2); hold on
    plot(t, double(h5read(file, '/signals/RV1')), 'DisplayName', 'RV1 [counts]');
    info = h5info(file, '/calibration');
    for g = info.Groups'
        name = extractAfter(g.Name, '/calibration/');
        if name == "events", continue; end
        stairs(h5read(file, [g.Name '/time']), h5read(file, [g.Name '/value']), ...
            'DisplayName', name + " (cal)");
    end
    legend; xlabel('time [s]'); hold off
end
