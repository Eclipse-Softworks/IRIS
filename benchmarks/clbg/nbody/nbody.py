import math

PI = 3.14159265358979323
SOLAR_MASS = 4.0 * PI * PI
DAYS_PER_YEAR = 365.24


def energy(x, y, z, vx, vy, vz, mass):
    e = 0.0
    for i in range(5):
        e += 0.5 * mass[i] * (vx[i] * vx[i] + vy[i] * vy[i] + vz[i] * vz[i])
        for j in range(i + 1, 5):
            dx = x[i] - x[j]
            dy = y[i] - y[j]
            dz = z[i] - z[j]
            dist = math.sqrt(dx * dx + dy * dy + dz * dz)
            e -= (mass[i] * mass[j]) / dist
    return e


def main():
    x = [0.0, 4.84143144246472090, 8.34336671824457987, 12.8943695621391310, 15.3796971148509165]
    y = [0.0, -1.16032004402742839, 4.12479856412430479, -15.1111514016986312, -25.9193146099879641]
    z = [0.0, -0.103622044471123109, -0.403523417114321381, -0.223307578892655734, 0.179258772950371181]
    vx = [
        0.0,
        0.00166007664274403694 * DAYS_PER_YEAR,
        -0.00276742510726862411 * DAYS_PER_YEAR,
        0.00296460137564761618 * DAYS_PER_YEAR,
        0.00268067772490389322 * DAYS_PER_YEAR,
    ]
    vy = [
        0.0,
        0.00769901118419740425 * DAYS_PER_YEAR,
        0.00499852801234917238 * DAYS_PER_YEAR,
        0.00237847173959480950 * DAYS_PER_YEAR,
        0.00162824170038242295 * DAYS_PER_YEAR,
    ]
    vz = [
        0.0,
        -0.0000690460016972063023 * DAYS_PER_YEAR,
        0.0000230417297573763929 * DAYS_PER_YEAR,
        -0.0000296589568540237556 * DAYS_PER_YEAR,
        -0.0000951592254519715870 * DAYS_PER_YEAR,
    ]
    mass = [
        SOLAR_MASS,
        0.000954791938424326609 * SOLAR_MASS,
        0.000285885980666130812 * SOLAR_MASS,
        0.0000436624404335156298 * SOLAR_MASS,
        0.0000515138902046611451 * SOLAR_MASS,
    ]

    px = sum(vx[i] * mass[i] for i in range(5))
    py = sum(vy[i] * mass[i] for i in range(5))
    pz = sum(vz[i] * mass[i] for i in range(5))
    vx[0] = -px / SOLAR_MASS
    vy[0] = -py / SOLAR_MASS
    vz[0] = -pz / SOLAR_MASS

    e0 = energy(x, y, z, vx, vy, vz, mass)
    dt = 0.01
    for _ in range(5000000):
        for i in range(5):
            xi, yi, zi = x[i], y[i], z[i]
            for j in range(i + 1, 5):
                dx = xi - x[j]
                dy = yi - y[j]
                dz = zi - z[j]
                d2 = dx * dx + dy * dy + dz * dz
                mag = dt / (d2 * math.sqrt(d2))
                vx[i] -= dx * mass[j] * mag
                vy[i] -= dy * mass[j] * mag
                vz[i] -= dz * mass[j] * mag
                vx[j] += dx * mass[i] * mag
                vy[j] += dy * mass[i] * mag
                vz[j] += dz * mass[i] * mag
        for i in range(5):
            x[i] += dt * vx[i]
            y[i] += dt * vy[i]
            z[i] += dt * vz[i]
    e1 = energy(x, y, z, vx, vy, vz, mass)
    print(int(e0 * 1000000000.0))
    print(int(e1 * 1000000000.0))


if __name__ == "__main__":
    main()
