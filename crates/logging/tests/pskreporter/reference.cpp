// Prints packets from WSJT-X's own builder, to make expected.txt.
// Compile with Network/PSKReporterIPFIX.cpp from the WSJT-X source and Qt Core.
#include <cstdio>
#include <QTimeZone>
#include "PSKReporterIPFIX.hpp"
using namespace PSKReporterIPFIX;

int main ()
{
  Receiver r {"K1ABC", "FN42", "Workstation 0.1.0", "", "FlexRadio"};
  QList<Spot> spots;
  for (int i = 0; i < 60; ++i)
    spots.append ({QString {"W%1XYZ"}.arg (i % 10), i % 3 ? "EN37" : "", i - 25
                   , static_cast<Radio::Frequency> (14074000 + i * 40), "FT8"
                   , QDateTime::fromSecsSinceEpoch (1798675200 + i, Qt::UTC)});
  auto show = [&] (QList<Spot> const& s, bool describe) {
    for (auto const& p : buildPackets (r, s, describe, 7, 0x12345678, 1798675300, maxUdpIpfixPayloadBytes ()))
      std::printf ("%d %s\n", p.spot_count, p.payload.toHex ().constData ());
  };
  show (spots, true);
  show (spots.mid (0, 1), false);
  show ({}, true);
}
